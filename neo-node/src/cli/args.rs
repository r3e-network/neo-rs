//! Flat `neo-node` flags shared by subcommands and legacy top-level options.

use super::commands::{NcspCommand, NodeCommand, UpgradeCommand};
use clap::Parser;
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[cfg_attr(feature = "admin", derive(Default))]
#[command(
    name = "neo-node",
    about = "AI-driven Neo N3 blockchain full node",
    version
)]
pub(crate) struct NodeCli {
    /// Optional subcommand; when omitted, legacy top-level flags run directly.
    #[command(subcommand)]
    pub command: Option<NodeCommand>,

    /// NCSP signing action selected by `neo-node ncsp`.
    #[arg(skip)]
    pub ncsp_command: Option<NcspCommand>,

    /// Self-upgrade action selected by `neo-node upgrade`.
    #[arg(skip)]
    pub upgrade_command: Option<UpgradeCommand>,

    /// Offline provisioning for a local Agent client.
    #[cfg(all(feature = "mcp", feature = "admin"))]
    #[arg(skip)]
    pub agent_command: Option<crate::mcp_stdio::bootstrap::Action>,

    /// Operation on an OS-managed node, never starts a second node in this process.
    #[arg(skip)]
    pub service_command: Option<crate::ops::service::Action>,

    /// Offline sync progress lookup (explicit ledger directory, JSON output).
    #[arg(skip)]
    pub sync_status: Option<(PathBuf, bool)>,

    /// Options for the isolated local network launcher.
    #[arg(skip)]
    pub devnet: Option<crate::ops::devnet::DevnetArgs>,

    /// Child lifetime is coupled to the local supervisor's stdin pipe.
    #[arg(long, hide = true, requires = "config")]
    pub devnet_member: bool,

    /// Shut down on stdin EOF as well as Ctrl+C (for local supervisors and tests).
    #[arg(long, global = true)]
    pub stop_on_eof: bool,

    /// Start the separate loopback MCP endpoint (read-only by default).
    #[cfg(all(feature = "mcp", feature = "admin"))]
    #[arg(
        long,
        global = true,
        requires = "agent_token_file",
        help_heading = "Local Agent"
    )]
    pub agent: bool,

    /// Port for --agent on 127.0.0.1 (default 49342). Does not enable it.
    #[cfg(all(feature = "mcp", feature = "admin"))]
    #[arg(long, global = true, value_parser = clap::value_parser!(u16).range(1..), help_heading = "Local Agent")]
    pub agent_port: Option<u16>,

    /// Private file containing the read-only Agent token (32-128 ASCII characters).
    #[cfg(all(feature = "mcp", feature = "admin"))]
    #[arg(long, global = true, value_name = "PATH", help_heading = "Local Agent")]
    pub agent_token_file: Option<PathBuf>,

    /// Separate credential for local mempool and readiness controls or single-validator
    /// devnet operations. Unsupported for NeoFS. Never grants signing or wallet access.
    #[cfg(all(feature = "mcp", feature = "admin"))]
    #[arg(
        long,
        global = true,
        value_name = "PATH",
        requires = "agent",
        help_heading = "Local Agent"
    )]
    pub agent_control_token_file: Option<PathBuf>,

    /// Start the separate read-only block explorer on 127.0.0.1.
    #[arg(long, global = true, help_heading = "Block Explorer")]
    pub explorer: bool,

    /// Port to use with --explorer. A port on its own starts no listener.
    #[arg(long, global = true, value_name = "PORT", help_heading = "Block Explorer",
        value_parser = clap::value_parser!(u16).range(1..))]
    pub explorer_port: Option<u16>,

    /// Optional path to a TOML configuration override file.
    ///
    /// When omitted, the node boots directly from the built-in golden profile
    /// selected by `--network` (defaulting to `mainnet`).
    #[arg(long, short = 'c', env = "NEO_CONFIG", value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Built-in zero-config network profile (`mainnet` or `testnet`).
    #[arg(long, value_name = "NETWORK", env = "NEO_NETWORK")]
    pub network: Option<String>,

    /// Deployment profile for this node. Use `neo-node roles` to inspect the available roles.
    #[arg(long, env = "NEO_ROLE", value_enum, ignore_case = true)]
    pub role: Option<crate::config::NodeRole>,

    /// Startup fills in the effective role. Remember when it came only
    /// from TOML so a subsequent profile edit cannot inherit it by mistake.
    #[cfg(feature = "admin")]
    #[arg(skip)]
    pub role_from_profile: bool,

    /// Opaque revision of the exact profile read at startup, if Web is enabled.
    #[cfg(feature = "admin")]
    #[arg(skip)]
    pub startup_profile_revision: Option<String>,

    /// Compressed N3 public key to monitor for votes, election or designation.
    #[arg(long, env = "NEO_ROLE_PUBLIC_KEY", value_name = "HEX")]
    pub role_public_key: Option<String>,

    /// Print the resolved role and service settings as JSON without starting the node.
    #[arg(long, global = true)]
    pub show_role: bool,

    #[arg(skip)]
    pub list_roles: bool,

    /// Explicit N3 option incompatible with the native storage process, if any.
    #[arg(skip)]
    pub n3_only_option: Option<String>,

    /// Native NeoFS storage node configuration (separate from N3 archive sync).
    #[arg(long, global = true, env = "NEO_NEOFS_CONFIG", value_name = "PATH")]
    pub neofs_config: Option<PathBuf>,

    /// Installed neofs-node executable. Defaults to a sibling of neo-node.
    #[arg(long, global = true, env = "NEO_NEOFS_BINARY", value_name = "PATH")]
    pub neofs_binary: Option<PathBuf>,

    /// Password file for the separate NeoFS storage wallet.
    #[arg(
        long,
        global = true,
        env = "NEO_NEOFS_WALLET_PASS_FILE",
        hide_env_values = true,
        value_name = "PATH"
    )]
    pub neofs_wallet_pass_file: Option<PathBuf>,

    /// Overrides the configured storage path.
    #[arg(
        long,
        value_name = "PATH",
        env = "NEO_STORAGE",
        help_heading = "Storage"
    )]
    pub storage: Option<PathBuf>,

    /// Overrides the storage backend (`memory`, `mdbx`, `hybrid`).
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

    /// Start the web administration console (default 127.0.0.1:49340).
    /// Only this command-line flag starts the management listener.
    #[cfg(feature = "admin")]
    #[arg(long, global = true, help_heading = "Admin Console")]
    pub web: bool,

    /// Override the port used with --web. Setting a port alone never starts the console.
    #[cfg(feature = "admin")]
    #[arg(
        long,
        global = true,
        value_name = "PORT",
        env = "NEO_ADMIN_PORT",
        help_heading = "Admin Console"
    )]
    pub admin_port: Option<u16>,

    /// Admin console bind address. Non-loopback requires a fixed token,
    /// --admin-trusted-proxy and --admin-public-origin.
    #[cfg(feature = "admin")]
    #[arg(
        long,
        global = true,
        value_name = "ADDR",
        env = "NEO_ADMIN_BIND",
        default_value = "127.0.0.1",
        help_heading = "Admin Console"
    )]
    pub admin_bind: String,

    /// Fixed admin token. Prefer --admin-token-file. Without either on
    /// loopback, a temporary login token is shown on the terminal once.
    /// Redirected stderr shows a temporary file path instead.
    #[cfg(feature = "admin")]
    #[arg(
        long,
        global = true,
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
        global = true,
        value_name = "ADDR",
        env = "NEO_ADMIN_TRUSTED_PROXY",
        help_heading = "Admin Console"
    )]
    pub admin_trusted_proxy: Option<std::net::IpAddr>,

    /// File containing the admin login token. Use owner-only permissions.
    #[cfg(feature = "admin")]
    #[arg(
        long,
        global = true,
        env = "NEO_ADMIN_TOKEN_FILE",
        value_name = "PATH",
        hide_env_values = true,
        conflicts_with = "admin_token",
        help_heading = "Admin Console"
    )]
    pub admin_token_file: Option<PathBuf>,

    /// Private JSON access policy with session limits, IP controls and authenticator data.
    #[cfg(feature = "admin")]
    #[arg(
        long,
        global = true,
        env = "NEO_ADMIN_POLICY_FILE",
        value_name = "PATH",
        help_heading = "Admin Console"
    )]
    pub admin_policy_file: Option<PathBuf>,

    /// Existing extra directory for online backups only. Does not permit wallet writes.
    #[cfg(feature = "admin")]
    #[arg(
        long,
        global = true,
        env = "NEO_ADMIN_BACKUP_ROOT",
        value_name = "PATH",
        help_heading = "Admin Console"
    )]
    pub admin_backup_root: Option<PathBuf>,

    /// Exact public HTTPS origin when the console runs behind a trusted proxy.
    #[cfg(feature = "admin")]
    #[arg(
        long,
        global = true,
        env = "NEO_ADMIN_PUBLIC_ORIGIN",
        value_name = "ORIGIN",
        help_heading = "Admin Console"
    )]
    pub admin_public_origin: Option<String>,

    /// Permit reviewed NEP-6 transfers or Council signatures after MFA enrollment. Isolates the signer from RPC.
    #[cfg(feature = "admin")]
    #[arg(long, global = true, requires = "web", help_heading = "Admin Console")]
    pub admin_signing: bool,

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

    /// Path to a file containing the RPC basic auth password (preferred over
    /// passing secrets on the command line). When unset, systemd
    /// `$CREDENTIALS_DIRECTORY/neo_rpc_pass` is checked automatically.
    #[arg(long, value_name = "PATH", help_heading = "RPC Server")]
    pub rpc_pass_file: Option<PathBuf>,

    /// PEM file with the RPC server certificate chain and matching unencrypted private key.
    /// Required for authenticated RPC on a non-loopback address.
    #[arg(
        long,
        value_name = "PATH",
        env = "NEO_RPC_TLS_CERT",
        help_heading = "RPC Server"
    )]
    pub rpc_tls_cert: Option<String>,

    /// Legacy certificate password option. Leave unset. RPC TLS rejects password-protected bundles.
    #[arg(
        long,
        value_name = "PASS",
        env = "NEO_RPC_TLS_PASS",
        hide_env_values = true,
        help_heading = "RPC Server"
    )]
    pub rpc_tls_cert_password: Option<String>,

    /// Legacy certificate password file. Leave unset for PEM and omit the
    /// systemd credential `neo_rpc_tls_cert_password` to avoid loading a password.
    #[arg(long, value_name = "PATH", help_heading = "RPC Server")]
    pub rpc_tls_cert_password_file: Option<PathBuf>,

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

    /// Override RPC allowed peer IP addresses or CIDR ranges (comma-separated, e.g. `127.0.0.1,10.20.0.0/16`).
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "IP_OR_CIDR",
        env = "NEO_RPC_ALLOWED_IPS",
        help_heading = "RPC Server"
    )]
    pub rpc_allowed_ips: Vec<String>,

    /// Override RPC disabled methods (comma-separated).
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "METHOD",
        env = "NEO_RPC_DISABLED_METHODS",
        help_heading = "RPC Server"
    )]
    pub rpc_disabled_methods: Vec<String>,

    /// Apply hardened RPC defaults (auth required, CORS disabled, wallet and relay methods disabled).
    #[arg(long, conflicts_with = "rpc_exchange", help_heading = "RPC Server")]
    pub rpc_hardened: bool,

    /// Apply exchange custody RPC defaults (auth required, CORS disabled, node-side wallet &
    /// consensus methods disabled, wallet_directory jailed off, while keeping sendrawtransaction
    /// and deposit/fee read RPCs enabled for offline HSM/MPC signing pipelines).
    #[arg(long, conflicts_with = "rpc_hardened", help_heading = "RPC Server")]
    pub rpc_exchange: bool,

    /// Enable TEE (Trusted Execution Environment) mode for wallet and mempool protection.
    #[cfg(feature = "tee")]
    #[arg(long, help_heading = "Security & Signers")]
    pub tee: bool,

    /// Automatically detect hardware TEE when available and fail closed if TEE setup fails.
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
    /// Standard .acc checkpoints require persistent storage (--backend mdbx --storage DIR).
    /// NCSP packages detected by extension or header use their own import path.
    /// If you have a `.zip` package, unzip it first and pass the inner `.acc` path.
    #[arg(
        long,
        value_name = "PATH",
        env = "NEO_IMPORT_ACC",
        help_heading = "Sync & Maintenance"
    )]
    pub import_acc: Option<PathBuf>,

    /// Verify and import an NCSP package before networking (v3 by default).
    #[arg(
        long,
        value_name = "PATH",
        env = "NEO_IMPORT_NCSP",
        conflicts_with = "import_acc",
        help_heading = "Sync & Maintenance"
    )]
    pub import_ncsp: Option<PathBuf>,

    /// Require an indexed NCSP v4 package signed by the operator key in
    /// NEO_NCSP_ML_DSA_PUBKEY for local imports and fast sync. No v3 or ACC fallback.
    #[arg(
        long,
        conflicts_with = "export_ncsp",
        help_heading = "Sync & Maintenance"
    )]
    pub trust_ncsp_indexes: bool,

    /// Require the exact operator-signed v4 file from ncsp inspect (package_sha256).
    /// Requires explicit index trust. On restart checks the installed source.
    #[arg(long, value_name = "HEX", value_parser = crate::config::parse_ncsp_package_sha256,
          help_heading = "Sync & Maintenance")]
    pub ncsp_package_sha256: Option<[u8; 32]>,

    #[arg(long, value_name = "FILE", help = super::commands::NCSP_POLICY_HELP,
          help_heading = "Sync & Maintenance")]
    pub ncsp_policy: Option<PathBuf>,

    /// Export an NCSP package and exit (v3 by default, v4 with --export-ncsp-indexes).
    #[arg(
        long,
        value_name = "PATH",
        conflicts_with_all = ["import_acc", "import_ncsp"],
        help_heading = "Sync & Maintenance"
    )]
    pub export_ncsp: Option<PathBuf>,

    /// Export available history and enabled ApplicationLogs, TokensTracker and
    /// StateReads at the current tip in NCSP v4. A known compact source retains
    /// its history limits.
    #[arg(
        long,
        requires = "export_ncsp",
        conflicts_with_all = [
            "export_ncsp_range", "export_ncsp_traceable_window",
            "export_ncsp_cutoff_storage", "export_ncsp_tokens_storage"
        ],
        help_heading = "Sync & Maintenance"
    )]
    pub export_ncsp_indexes: bool,

    /// Optional inclusive height range `0..=TIP` for `--export-ncsp` (defaults to `0..=tip`).
    #[arg(
        long,
        value_name = "START..=END",
        requires = "export_ncsp",
        help_heading = "Sync & Maintenance"
    )]
    pub export_ncsp_range: Option<String>,

    /// Trailing blocks preserved in the `NCSP v3` cutoff anchor window (defaults to `MaxTraceableBlocks`).
    #[arg(
        long,
        value_name = "BLOCKS",
        requires = "export_ncsp",
        help_heading = "Sync & Maintenance"
    )]
    pub export_ncsp_traceable_window: Option<u32>,

    /// Zstd compression level (`1..=22`) for `--export-ncsp`.
    #[arg(
        long,
        value_name = "LEVEL",
        default_value_t = crate::sync::ncsp::DEFAULT_ZSTD_LEVEL,
        requires = "export_ncsp",
        help_heading = "Sync & Maintenance"
    )]
    pub export_ncsp_zstd_level: i32,

    /// Optional storage directory at `cutoff_height` to export a stateful `NCSP v3` package
    /// with full replayable Section 7 tail blocks (`cutoff+1..=tip`). When omitted, exports
    /// a single-store `NCSP v3` state snapshot (`cutoff == tip`, zero tail blocks).
    #[arg(
        long,
        value_name = "PATH",
        requires = "export_ncsp",
        help_heading = "Sync & Maintenance"
    )]
    pub export_ncsp_cutoff_storage: Option<String>,

    /// Optional `TokensTracker` storage directory to extract Section 6 non-native
    /// holder hints (amounts stripped) for `NCSP v3` export.
    #[arg(
        long,
        value_name = "PATH",
        requires = "export_ncsp",
        help_heading = "Sync & Maintenance"
    )]
    pub export_ncsp_tokens_storage: Option<String>,

    /// Trusted NCSP state root (`HEIGHT:ROOT`) at the v3 or indexed v4 package tip.
    /// Must match any configured fast_sync.trusted_state_root.
    #[arg(
        long,
        value_name = "HEIGHT:ROOT",
        env = "NEO_TRUSTED_STATE_ROOT",
        help_heading = "Sync & Maintenance"
    )]
    pub trusted_state_root: Option<String>,

    /// Exit after a local ACC/NCSP import, fast sync or NeoFS archive sync.
    #[arg(long, help_heading = "Sync & Maintenance")]
    pub import_only: bool,

    /// Back up the initialized ledger and its open stores, then exit.
    ///
    /// Each store is flushed and checkpointed by its provider (`MDBX + StaticFiles`),
    /// so the copy is a point in time rather than a raw file copy of a live store.
    /// The directory must not exist. This command never initializes genesis.
    /// `scripts/restore-backup.sh` puts the backup back in place.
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
    /// nothing. It covers the chain store only and supports MDBX / hybrid backends.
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

    /// Run read-only local health diagnostics (clock, storage layout, mmap limits), then exit.
    #[arg(
        long,
        conflicts_with = "import_acc",
        help_heading = "Sync & Maintenance"
    )]
    pub doctor: bool,

    /// Repair recoverable torn operational JSONL tails during `--doctor` (never touches consensus watermarks).
    #[arg(long, default_value_t = false, help_heading = "Sync & Maintenance")]
    pub doctor_repair: bool,

    /// Run a self-supervising parent watchdog that respawns neo-node after crashes with backoff.
    #[arg(long, default_value_t = false, help_heading = "Sync & Maintenance")]
    pub supervise: bool,

    /// Automatically check for and apply verified N3 node updates (implies --supervise).
    /// With --check-config, validate the launch options without starting the watchdog or updating.
    #[arg(long, global = true, help_heading = "Sync & Maintenance")]
    pub autoupgrade: bool,

    /// Enable the constitutionally clamped local autonomous self-healing SRE runtime (`ai-diagnostics` feature).
    #[arg(long, default_value_t = false, help_heading = "Sync & Maintenance")]
    pub autopilot: bool,

    /// Maximum consecutive crash restarts under `--supervise` before exiting with 78.
    /// Zero disables crash restarts. A configuration check never restarts.
    #[arg(long, default_value_t = crate::ops::supervisor::DEFAULT_MAX_CRASH_RESTARTS, help_heading = "Sync & Maintenance")]
    pub max_crash_restarts: u32,

    /// Generate a role-specific TOML configuration and exit.
    #[arg(
        long,
        value_name = "ROLE",
        value_enum,
        ignore_case = true,
        conflicts_with = "import_acc",
        help_heading = "Sync & Maintenance"
    )]
    pub init_config: Option<crate::config::NodeRole>,

    /// Destination path for `--init-config` (prints to stdout when omitted).
    #[arg(
        long,
        value_name = "PATH",
        requires = "init_config",
        help_heading = "Sync & Maintenance"
    )]
    pub init_output: Option<PathBuf>,

    /// Decode a Neo N3 identifier (`N...` address, `0x` hex, or LE Base64) and print all canonical forms, then exit.
    #[arg(
        long,
        value_name = "ID",
        conflicts_with = "import_acc",
        help_heading = "Sync & Maintenance"
    )]
    pub decode_id: Option<String>,

    /// Export blocks in inclusive height range `--export-range START..=END` to a Neo `.acc` file, then exit.
    #[arg(
        long,
        value_name = "PATH",
        requires = "export_range",
        conflicts_with = "import_acc",
        help_heading = "Sync & Maintenance"
    )]
    pub export_acc: Option<PathBuf>,

    /// Inclusive block height range `START..=END` (e.g. `0..=1000`) for `--export-acc`.
    #[arg(
        long,
        value_name = "START..=END",
        requires = "export_acc",
        help_heading = "Sync & Maintenance"
    )]
    pub export_range: Option<String>,

    /// Retired legacy migration source directory flag (always fails closed).
    #[arg(
        long,
        value_name = "SRC_DIR",
        requires = "migrate_engine_to",
        conflicts_with = "import_acc",
        help_heading = "Sync & Maintenance"
    )]
    pub migrate_engine_from: Option<PathBuf>,

    /// Target MDBX + StaticFiles directory for offline streaming migration (must not exist).
    #[arg(
        long,
        value_name = "DST_DIR",
        requires = "migrate_engine_from",
        conflicts_with = "import_acc",
        help_heading = "Sync & Maintenance"
    )]
    pub migrate_engine_to: Option<PathBuf>,

    /// Stream live contract storage entries to a JSONL or CSV file (`StorageDumper`), then exit.
    #[arg(
        long,
        value_name = "PATH",
        conflicts_with = "import_acc",
        help_heading = "Sync & Maintenance"
    )]
    pub dump_storage: Option<PathBuf>,

    /// Output format (`jsonl` or `csv`) for `--dump-storage`.
    #[arg(
        long,
        value_name = "FORMAT",
        default_value = "jsonl",
        requires = "dump_storage",
        help_heading = "Sync & Maintenance"
    )]
    pub dump_format: String,

    /// Optional contract ID filter for `--dump-storage` (e.g. `-6` for GasToken).
    #[arg(
        long,
        value_name = "ID",
        allow_hyphen_values = true,
        requires = "dump_storage",
        help_heading = "Sync & Maintenance"
    )]
    pub dump_contract: Option<i32>,

    /// Bootstrap the chain from a sync package (or `--fast-sync-url`) before networking.
    ///
    /// Equivalent to `[fast_sync] enabled = true` in the profile: when
    /// `--fast-sync-url` is omitted, a MainNet node downloads the signed
    /// NCSP catalog and a TestNet node downloads the NGD catalog.
    /// Pass `--fast-sync-url https://sync.ngd.network/config.json` to use the
    /// NGD package. An explicit local import takes precedence.
    #[arg(long, env = "NEO_FAST_SYNC", help_heading = "Sync & Maintenance")]
    pub fast_sync: bool,

    /// Disable package downloads for this launch, including explicit URLs and --fast-sync.
    /// Local imports, NeoFS block sync and normal P2P catch-up are separate.
    #[arg(long, help_heading = "Sync & Maintenance")]
    pub no_fast_sync: bool,

    /// Optional custom download URL for fast sync (`.acc.zip`, `.acc`, `.ncsp`, or a `.json` catalog).
    ///
    /// Passing this flag automatically enables fast sync. An NGD catalog or
    /// `.acc` URL selects the NGD package. Leave unset to use the default
    /// MainNet NCSP catalog or the TestNet NGD catalog.
    #[arg(
        long,
        value_name = "URL",
        alias = "fast-sync-package-url",
        env = "NEO_FAST_SYNC_URL",
        help_heading = "Sync & Maintenance"
    )]
    pub fast_sync_url: Option<String>,

    /// Optional expected 32-character hex MD5 checksum for `--fast-sync-url`.
    #[arg(
        long,
        value_name = "HEX",
        env = "NEO_FAST_SYNC_MD5",
        help_heading = "Sync & Maintenance"
    )]
    pub fast_sync_md5: Option<String>,

    /// Concurrent HTTP `Range` connections used by fast sync downloads (clamped to `1..=64`).
    #[arg(
        long,
        value_name = "N",
        env = "NEO_FAST_SYNC_CONNECTIONS",
        help_heading = "Sync & Maintenance"
    )]
    pub fast_sync_connections: Option<usize>,

    /// Keep the downloaded fast-sync package archive after import completes.
    #[arg(
        long,
        env = "NEO_FAST_SYNC_KEEP_PACKAGE",
        help_heading = "Sync & Maintenance"
    )]
    pub fast_sync_keep_package: bool,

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
        default_value_t = crate::ops::health::DEFAULT_BIND.to_string(),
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

    /// Fail /healthz, /readyz when connected P2P peers drop below this quorum
    /// (prevents eclipse/isolated nodes from passing readiness with lag == 0).
    /// Defaults to 0 (disabled). Recommended for exchange HA clusters: 3.
    #[arg(
        long,
        value_name = "PEERS",
        env = "NEO_HEALTH_MIN_PEERS",
        help_heading = "Health & Metrics"
    )]
    pub health_min_peers: Option<u32>,

    /// Fail /healthz, /readyz when the latest committed block timestamp lags
    /// (or leads, under severe host NTP clock skew) wall clock time by more than
    /// this many seconds. Defaults to 0 (disabled). Recommended for exchanges: 120.
    #[arg(
        long,
        value_name = "SECONDS",
        env = "NEO_HEALTH_MAX_BLOCK_AGE_SECS",
        help_heading = "Health & Metrics"
    )]
    pub health_max_block_age_secs: Option<u64>,

    /// Graceful load-balancer drain window (seconds) after SIGTERM/upgrade trigger
    /// before closing RPC listeners. During drain, `/healthz` and `/readyz` return
    /// 503 while `/live` stays 200 OK and in-flight RPCs complete cleanly.
    /// Defaults to 0 (instant shutdown). Recommended for zero-downtime HA clusters: 15.
    #[arg(
        long,
        value_name = "SECONDS",
        env = "NEO_SHUTDOWN_DRAIN_SECS",
        default_value_t = 0,
        help_heading = "Health & Metrics"
    )]
    pub shutdown_drain_secs: u64,

    /// Directory holding staged upgrade plans, binaries, and rollback backups
    /// for `neo-node upgrade` and `--supervise` live hot-swap.
    #[arg(
        long,
        value_name = "PATH",
        env = "NEO_UPGRADE_DIR",
        help_heading = "Sync & Maintenance"
    )]
    pub upgrade_dir: Option<PathBuf>,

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

    /// Offload MPT state-root computation onto the bounded async Stage-B worker thread.
    ///
    /// Default is `false` (classic synchronous commit, serving as the `--state-root-sync`
    /// kill-switch). When enabled, Stage A journals each changeset under `0xf5` for crash
    /// recovery and `StateValidator` / shutdown insert a completion barrier.
    #[arg(long, env = "NEO_STATE_ROOT_ASYNC", help_heading = "State Root")]
    pub state_root_async: bool,

    /// Kill-switch forcing synchronous MPT state-root commits even if `NEO_STATE_ROOT_ASYNC` is set.
    #[arg(long, conflicts_with = "state_root_async", help_heading = "State Root")]
    pub state_root_sync: bool,

    /// Overrides `[execution].mode` (`auto`, `canonical`, or `verify`).
    #[arg(
        long,
        value_name = "MODE",
        env = "NEO_EXECUTION_MODE",
        help_heading = "Execution"
    )]
    pub execution_mode: Option<String>,

    /// Kill-switch disabling speculative/Block-STM parallel execution even if enabled in config.
    #[arg(long, help_heading = "Execution")]
    pub execution_serial: bool,

    /// Path to a NEP-6 wallet for a signing role.
    #[arg(
        long,
        global = true,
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

    /// Path to a file containing the NEP-6 wallet password (preferred over
    /// passing secrets on the command line). When unset, systemd
    /// `$CREDENTIALS_DIRECTORY/neo_wallet_password` is checked automatically.
    #[arg(
        long,
        global = true,
        value_name = "PATH",
        help_heading = "Security & Signers"
    )]
    pub wallet_password_file: Option<PathBuf>,

    /// Internal target RPC URL populated by `neo-node tui`.
    #[arg(long, hide = true)]
    pub tui_rpc: Option<String>,

    /// Refresh interval (ms) used by `neo-node tui`.
    #[arg(long, hide = true, default_value_t = 1000)]
    pub tui_interval_ms: u64,

    /// Emit one dashboard frame and exit (`neo-node tui --once`).
    #[arg(long, hide = true)]
    pub tui_once: bool,

    /// Internal audit log path populated by `neo-node verify-audit`.
    #[arg(long, hide = true)]
    pub verify_audit: Option<PathBuf>,

    /// Internal wallet path populated by `neo-node wallet info`.
    #[arg(long, hide = true)]
    pub wallet_info_path: Option<PathBuf>,

    /// Internal flag populated by `neo-node rebuild-mpt`.
    #[arg(long, hide = true)]
    pub rebuild_mpt: bool,

    /// Internal target height populated by `neo-node rebuild-mpt --height`.
    #[arg(long, hide = true)]
    pub rebuild_mpt_height: Option<u32>,

    /// Internal flag populated by `neo-node rebuild-mpt --full-state`.
    #[arg(long, hide = true)]
    pub rebuild_mpt_full_state: bool,

    /// Sandboxed WASM/WAT ExEx plugin path(s) notified on every committed block (requires `--features exex-wasm`).
    #[arg(
        long = "exex-wasm-plugin",
        value_name = "PATH",
        help_heading = "Extensions"
    )]
    pub exex_wasm_plugins: Vec<PathBuf>,

    /// Optional TCP bind address for serving `Extension0` state-sync sidecar range proofs.
    #[arg(
        long,
        value_name = "ADDR",
        env = "NEO_STATE_SYNC_SIDECAR_BIND",
        help_heading = "State Root"
    )]
    pub state_sync_sidecar_bind: Option<String>,

    /// Internal peer address populated by `neo-node snap-sync --peer`.
    #[arg(long, hide = true)]
    pub snap_sync_peer: Option<String>,

    /// Internal trusted root populated by `neo-node snap-sync --root`.
    #[arg(long, hide = true)]
    pub snap_sync_root: Option<String>,

    /// Internal chunk size populated by `neo-node snap-sync --chunk-size`.
    #[arg(long, hide = true, default_value_t = 4096)]
    pub snap_sync_chunk_size: u32,

    /// Internal retention floor populated by `neo-node prune-history --keep-from-height`.
    #[arg(long, hide = true)]
    pub prune_history_keep_from: Option<u32>,

    /// Internal snapshot bundle export directory populated by `snapshot-export`.
    #[arg(long, hide = true)]
    pub snapshot_export_dir: Option<PathBuf>,

    /// Internal snapshot bundle import directory populated by `snapshot-import`.
    #[arg(long, hide = true)]
    pub snapshot_import_dir: Option<PathBuf>,

    /// Internal snapshot bundle network magic.
    #[arg(long, hide = true, default_value_t = 860_833_102)]
    pub snapshot_network_magic: u32,

    /// Internal snapshot bundle root block index.
    #[arg(long, hide = true)]
    pub snapshot_root_index: Option<u32>,

    /// Internal snapshot bundle root hash.
    #[arg(long, hide = true)]
    pub snapshot_root_hash: Option<String>,

    /// Internal NeoFS snapshot container ID.
    #[arg(long, hide = true)]
    pub neofs_snap_container: Option<String>,

    /// Internal NeoFS storage node endpoints for `neofs-snap-sync`.
    #[arg(long, hide = true)]
    pub neofs_snap_addresses: Vec<String>,

    /// Internal worker count for `neofs-snap-sync`.
    #[arg(long, hide = true, default_value_t = 8)]
    pub neofs_snap_workers: usize,

    /// Internal RPC endpoint populated by `neo-node mcp --rpc`.
    #[arg(long, hide = true)]
    pub mcp_rpc: Option<String>,

    /// Explicit external agent connection. Never enable a listener from a client option.
    #[arg(skip)]
    pub mcp_agent: Option<(String, PathBuf)>,

    /// Internal backup directory populated by `neo-node db verify-backup`.
    #[arg(long, hide = true)]
    pub verify_backup_dir: Option<PathBuf>,

    /// Internal backup directory populated by `neo-node db restore`.
    #[arg(long, hide = true)]
    pub restore_backup_dir: Option<PathBuf>,

    /// Internal destination root populated by `neo-node db restore --to`.
    #[arg(long, hide = true)]
    pub restore_backup_to: Option<PathBuf>,

    /// Internal dry-run flag populated by `neo-node db restore --dry-run`.
    #[arg(long, hide = true, default_value_t = false)]
    pub restore_backup_dry_run: bool,
}
