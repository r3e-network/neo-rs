//! Command-line interface definitions for neo-node.

use clap::Parser;
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(
    name = "neo-node",
    about = "AI-driven Neo N3 blockchain full node",
    version
)]
pub(crate) struct NodeCli {
    /// Path to the TOML configuration file.
    #[arg(
        long,
        short = 'c',
        default_value = "neo_mainnet_node.toml",
        env = "NEO_CONFIG",
        value_name = "PATH"
    )]
    pub config: PathBuf,

    /// Overrides the configured storage path.
    #[arg(
        long,
        value_name = "PATH",
        env = "NEO_STORAGE",
        help_heading = "Storage"
    )]
    pub storage: Option<PathBuf>,

    /// Overrides the storage backend (memory, rocksdb, mdbx, hybrid).
    #[arg(
        long,
        value_name = "BACKEND",
        env = "NEO_BACKEND",
        help_heading = "Storage"
    )]
    pub backend: Option<String>,

    /// Open storage read-only (offline checks only).
    #[arg(long, env = "NEO_STORAGE_READONLY", help_heading = "Storage")]
    pub storage_read_only: bool,

    /// Overrides the network magic used during the P2P handshake.
    #[arg(
        long,
        value_name = "MAGIC",
        env = "NEO_NETWORK_MAGIC",
        help_heading = "Networking"
    )]
    pub network_magic: Option<u32>,

    /// Overrides the P2P listening port.
    #[arg(
        long,
        value_name = "PORT",
        env = "NEO_LISTEN_PORT",
        help_heading = "Networking"
    )]
    pub listen_port: Option<u16>,

    /// Replaces the configured seed nodes (comma separated).
    #[arg(
        long = "seed",
        value_delimiter = ',',
        value_name = "HOST:PORT",
        env = "NEO_SEED_NODES",
        help_heading = "Networking"
    )]
    pub seed_nodes: Vec<String>,

    /// Overrides the maximum number of concurrent connections.
    #[arg(
        long,
        value_name = "N",
        env = "NEO_MAX_CONNECTIONS",
        help_heading = "Networking"
    )]
    pub max_connections: Option<usize>,

    /// Overrides the minimum desired number of peers.
    #[arg(
        long,
        value_name = "N",
        env = "NEO_MIN_CONNECTIONS",
        help_heading = "Networking"
    )]
    pub min_connections: Option<usize>,

    /// Overrides the per-address connection cap.
    #[arg(
        long,
        value_name = "N",
        env = "NEO_MAX_CONNECTIONS_PER_ADDRESS",
        help_heading = "Networking"
    )]
    pub max_connections_per_address: Option<usize>,

    /// Maximum broadcast history entries to retain in memory.
    #[arg(
        long,
        value_name = "N",
        env = "NEO_BROADCAST_HISTORY_LIMIT",
        help_heading = "Networking"
    )]
    pub broadcast_history_limit: Option<usize>,

    /// Disables compression for outbound connections.
    #[arg(long, env = "NEO_DISABLE_COMPRESSION", help_heading = "Networking")]
    pub disable_compression: bool,

    /// Overrides the block time in seconds.
    #[arg(
        long,
        value_name = "SECONDS",
        env = "NEO_BLOCK_TIME",
        help_heading = "Networking"
    )]
    pub block_time: Option<u64>,

    /// Run in daemon mode (no console output except errors).
    #[arg(long, short = 'd', env = "NEO_DAEMON")]
    pub daemon: bool,

    /// Enable the web admin console on this port (loopback by default).
    #[cfg(feature = "admin")]
    #[arg(
        long,
        value_name = "PORT",
        env = "NEO_ADMIN_PORT",
        help_heading = "Admin Console"
    )]
    pub admin_port: Option<u16>,

    /// Admin console bind address (loopback unless a token is configured).
    #[cfg(feature = "admin")]
    #[arg(
        long,
        value_name = "ADDR",
        env = "NEO_ADMIN_BIND",
        default_value = "127.0.0.1",
        help_heading = "Admin Console"
    )]
    pub admin_bind: String,

    /// Admin console bearer token; required for non-loopback binds. When
    /// unset on a loopback bind, an ephemeral token is generated per boot and
    /// logged once.
    #[cfg(feature = "admin")]
    #[arg(
        long,
        value_name = "TOKEN",
        env = "NEO_ADMIN_TOKEN",
        hide_env_values = true,
        help_heading = "Admin Console"
    )]
    pub admin_token: Option<String>,

    /// Reverse proxy the admin console accepts requests from (it must append
    /// `X-Forwarded-For`). Other connections are refused; set this when a TLS
    /// terminating proxy fronts the console so clients are throttled
    /// individually.
    #[cfg(feature = "admin")]
    #[arg(
        long,
        value_name = "ADDR",
        env = "NEO_ADMIN_TRUSTED_PROXY",
        help_heading = "Admin Console"
    )]
    pub admin_trusted_proxy: Option<std::net::IpAddr>,

    /// Override RPC bind address.
    #[arg(
        long,
        value_name = "ADDR",
        env = "NEO_RPC_BIND",
        help_heading = "RPC Server"
    )]
    pub rpc_bind: Option<String>,

    /// Override RPC port.
    #[arg(
        long,
        value_name = "PORT",
        env = "NEO_RPC_PORT",
        help_heading = "RPC Server"
    )]
    pub rpc_port: Option<u16>,

    /// Disable RPC CORS.
    #[arg(long, env = "NEO_RPC_DISABLE_CORS", help_heading = "RPC Server")]
    pub rpc_disable_cors: bool,

    /// Override RPC basic auth username.
    #[arg(
        long,
        value_name = "USER",
        env = "NEO_RPC_USER",
        hide_env_values = true,
        help_heading = "RPC Server"
    )]
    pub rpc_user: Option<String>,

    /// Override RPC basic auth password.
    #[arg(
        long,
        value_name = "PASS",
        env = "NEO_RPC_PASS",
        hide_env_values = true,
        help_heading = "RPC Server"
    )]
    pub rpc_pass: Option<String>,

    /// Override RPC TLS certificate path.
    #[arg(
        long,
        value_name = "PATH",
        env = "NEO_RPC_TLS_CERT",
        help_heading = "RPC Server"
    )]
    pub rpc_tls_cert: Option<String>,

    /// Override RPC TLS certificate password.
    #[arg(
        long,
        value_name = "PASS",
        env = "NEO_RPC_TLS_PASS",
        hide_env_values = true,
        help_heading = "RPC Server"
    )]
    pub rpc_tls_cert_password: Option<String>,

    /// Override logging path.
    #[arg(
        long,
        value_name = "PATH",
        env = "NEO_LOG_PATH",
        help_heading = "Logging"
    )]
    pub logging_path: Option<String>,

    /// Override logging level.
    #[arg(
        long,
        value_name = "LEVEL",
        env = "NEO_LOG_LEVEL",
        help_heading = "Logging"
    )]
    pub logging_level: Option<String>,

    /// Override logging format.
    #[arg(
        long,
        value_name = "FORMAT",
        env = "NEO_LOG_FORMAT",
        help_heading = "Logging"
    )]
    pub logging_format: Option<String>,

    /// Override RPC allowed CORS origins (comma-separated).
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "ORIGIN",
        env = "NEO_RPC_ALLOW_ORIGINS",
        help_heading = "RPC Server"
    )]
    pub rpc_allow_origins: Vec<String>,

    /// Override RPC disabled methods (comma-separated).
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "METHOD",
        env = "NEO_RPC_DISABLED_METHODS",
        help_heading = "RPC Server"
    )]
    pub rpc_disabled_methods: Vec<String>,

    /// Apply hardened RPC defaults (auth required, CORS disabled, common risky methods disabled).
    #[arg(long, help_heading = "RPC Server")]
    pub rpc_hardened: bool,

    /// Enable TEE (Trusted Execution Environment) mode for wallet and mempool protection.
    #[cfg(feature = "tee")]
    #[arg(long, help_heading = "Security & Signers")]
    pub tee: bool,

    /// Automatically enable TEE when available; fall back to ordinary mode if TEE setup fails.
    #[cfg(feature = "tee")]
    #[arg(long, conflicts_with = "tee", help_heading = "Security & Signers")]
    pub tee_auto: bool,

    /// Path to store TEE sealed data.
    #[cfg(feature = "tee")]
    #[arg(
        long,
        value_name = "PATH",
        default_value = "./tee_data",
        help_heading = "Security & Signers"
    )]
    pub tee_data_path: PathBuf,

    /// TEE fair ordering policy (fcfs, batched, commit-reveal).
    #[cfg(feature = "tee")]
    #[arg(
        long,
        value_name = "POLICY",
        default_value = "batched",
        help_heading = "Security & Signers"
    )]
    pub tee_ordering_policy: String,

    /// Enable HSM (Hardware Security Module) mode for wallet signing.
    #[cfg(feature = "hsm")]
    #[arg(long, help_heading = "Security & Signers")]
    pub hsm: bool,

    /// HSM device type (ledger or pkcs11).
    #[cfg(feature = "hsm")]
    #[arg(
        long,
        value_name = "DEVICE",
        default_value = "ledger",
        help_heading = "Security & Signers"
    )]
    pub hsm_device: String,

    /// PKCS#11 library path (required for pkcs11 device type).
    #[cfg(feature = "hsm")]
    #[arg(long, value_name = "PATH", help_heading = "Security & Signers")]
    pub hsm_pkcs11_lib: Option<PathBuf>,

    /// HSM slot ID for PKCS#11 or Ledger device index.
    #[cfg(feature = "hsm")]
    #[arg(
        long,
        value_name = "SLOT",
        default_value = "0",
        help_heading = "Security & Signers"
    )]
    pub hsm_slot: u64,

    /// HSM key ID or derivation path (e.g., m/44'/888'/0'/0/0 for Ledger).
    #[cfg(feature = "hsm")]
    #[arg(long, value_name = "KEY_ID", help_heading = "Security & Signers")]
    pub hsm_key_id: Option<String>,

    /// Skip interactive PIN prompt (for testing only, not recommended).
    #[cfg(feature = "hsm")]
    #[arg(long, help_heading = "Security & Signers")]
    pub hsm_no_pin: bool,

    /// Validate configuration and exit without starting the node.
    #[arg(long, help_heading = "Sync & Maintenance")]
    pub check_config: bool,

    /// Validate storage backend connectivity and exit without starting the node.
    #[arg(long, help_heading = "Sync & Maintenance")]
    pub check_storage: bool,

    /// Run both config and storage checks, then exit.
    #[arg(long, help_heading = "Sync & Maintenance")]
    pub check_all: bool,

    /// Import blocks from a Neo `.acc` file before starting networking.
    ///
    /// The file format is the standard offline package payload used by Neo tooling.
    /// If you have a `.zip` package, unzip it first and pass the inner `.acc` path.
    #[arg(
        long,
        value_name = "PATH",
        env = "NEO_IMPORT_ACC",
        help_heading = "Sync & Maintenance"
    )]
    pub import_acc: Option<PathBuf>,

    /// Exit after finishing `--import-acc` instead of starting the node.
    #[arg(long, requires = "import_acc", help_heading = "Sync & Maintenance")]
    pub import_only: bool,

    /// Copy every open store into a consistent backup directory, then exit.
    ///
    /// Each store is flushed and checkpointed by RocksDB itself, so the copy
    /// is a point in time rather than a file-level snapshot of a live store.
    /// The directory must not exist. Requires a RocksDB storage backend.
    /// `scripts/restore-backup.sh` puts it back in place.
    #[arg(
        long,
        value_name = "PATH",
        env = "NEO_BACKUP_DIR",
        conflicts_with = "import_acc",
        help_heading = "Sync & Maintenance"
    )]
    pub backup_dir: Option<PathBuf>,

    /// Print how much every table of the store holds, then exit.
    ///
    /// The store is not split into tables on disk, so every live entry is
    /// streamed once and grouped by its leading key bytes. That reads the
    /// whole store: seconds on a small node, minutes on a large one.
    ///
    /// No node is started: the store is opened read-only, so the report changes
    /// nothing. It covers the chain store only and needs the RocksDB backend.
    /// A store that a running node holds can be read this way too, though the
    /// figures are then taken while the node writes; the admin console reports
    /// every open store of a running node.
    #[arg(
        long,
        env = "NEO_DB_STAT",
        conflicts_with = "import_acc",
        help_heading = "Sync & Maintenance"
    )]
    pub db_stat: bool,

    /// Bootstrap the chain from an NGD data package before networking.
    ///
    /// Equivalent to `[fast_sync] enabled = true` in the profile: the node
    /// downloads the smallest matching package from the NGD sync catalog
    /// (MD5-verified, resumable), imports it with the accelerated importer,
    /// and then joins the network for the tail sync. An explicit
    /// `--import-acc` path takes precedence.
    #[arg(long, env = "NEO_FAST_SYNC", help_heading = "Sync & Maintenance")]
    pub fast_sync: bool,

    /// Bootstrap the chain from a NeoFS archive container before networking.
    ///
    /// Equivalent to `[neofs_sync] enabled = true` in the profile: the node
    /// streams the container's block objects (one serialized block per
    /// object, indexed by a numeric attribute) through the regular import
    /// path, then joins the network for the tail sync. An explicit
    /// `--import-acc` path takes precedence. Requires the `neofs-sync`
    /// build feature.
    #[arg(long, env = "NEO_NEOFS_SYNC", help_heading = "Sync & Maintenance")]
    pub neofs_sync: bool,

    /// Enable the health and metrics HTTP listener (`/live`, `/healthz`, `/readyz`,
    /// `/health`, `/ready`, `/metrics`) on this port. Also opened by an enabled
    /// `[telemetry.metrics]` section.
    #[arg(
        long,
        value_name = "PORT",
        env = "NEO_HEALTH_PORT",
        help_heading = "Health & Metrics"
    )]
    pub health_port: Option<u16>,

    /// Address for the health and metrics listener (loopback only by default).
    ///
    /// The routes are unauthenticated: bind another address only for a trusted
    /// scraper that cannot reach the node over loopback.
    #[arg(
        long,
        value_name = "ADDR",
        env = "NEO_HEALTH_BIND",
        default_value_t = crate::health::DEFAULT_BIND.to_string(),
        help_heading = "Health & Metrics"
    )]
    pub health_bind: String,

    /// Fail /healthz, /readyz (and the /health, /ready aliases) when the header lag
    /// exceeds this value (blocks). Defaults to 300; 0 disables the check.
    #[arg(
        long,
        value_name = "BLOCKS",
        env = "NEO_HEALTH_MAX_HEADER_LAG",
        help_heading = "Health & Metrics"
    )]
    pub health_max_header_lag: Option<u32>,

    /// Enable state root calculation and validation.
    #[arg(
        long,
        env = "NEO_STATE_ROOT",
        alias = "stateroot",
        help_heading = "State Root"
    )]
    pub state_root: bool,

    /// Path to store state root data (defaults to StateRoot subdirectory of storage path).
    #[arg(
        long,
        value_name = "PATH",
        env = "NEO_STATE_ROOT_PATH",
        help_heading = "State Root"
    )]
    pub state_root_path: Option<PathBuf>,

    /// Enable full state history tracking (keeps all historical state, increases storage usage).
    #[arg(long, env = "NEO_STATE_ROOT_FULL_STATE", help_heading = "State Root")]
    pub state_root_full_state: bool,

    /// Path to NEP-6 wallet file for validator mode.
    #[arg(
        long,
        value_name = "PATH",
        env = "NEO_WALLET",
        help_heading = "Security & Signers"
    )]
    pub wallet: Option<PathBuf>,

    /// Password for the NEP-6 wallet file.
    #[arg(
        long,
        value_name = "PASSWORD",
        env = "NEO_WALLET_PASSWORD",
        hide_env_values = true,
        help_heading = "Security & Signers"
    )]
    pub wallet_password: Option<String>,

    /// Migrate from neo-cli or neo-go data directory.
    ///
    /// Automatically detects the implementation type (neo-cli C# or neo-go) and migrates:
    /// - RocksDB/LevelDB storage
    /// - Block data and state
    /// - Protocol configuration
    /// - Continues syncing from the last block height
    ///
    /// Example: --migrate-from /path/to/neo-cli
    #[arg(
        long,
        value_name = "PATH",
        env = "NEO_MIGRATE_FROM",
        help_heading = "Migration"
    )]
    pub migrate_from: Option<PathBuf>,

    /// Force migration type (neo-cli or neo-go) instead of auto-detection.
    #[arg(
        long,
        value_name = "TYPE",
        env = "NEO_MIGRATE_TYPE",
        requires = "migrate_from",
        help_heading = "Migration"
    )]
    pub migrate_type: Option<String>,

    /// Skip storage migration, only import configuration.
    #[arg(long, requires = "migrate_from", help_heading = "Migration")]
    pub migrate_config_only: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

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
        let bind = crate::health::resolve_bind(&cli.health_bind, 9090).expect("default bind");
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
            !crate::health::resolve_bind(&cli.health_bind, 9090)
                .expect("any")
                .ip()
                .is_loopback()
        );
        // A host name is reported instead of resolved or silently widened.
        assert!(crate::health::resolve_bind("localhost", 9090).is_err());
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
}
