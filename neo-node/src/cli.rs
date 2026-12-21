//! Command-line interface definitions for neo-node.

use clap::{Parser, Subcommand};
use std::path::PathBuf;

/// Optional modern subcommand interface (all legacy top-level flags remain supported).
#[derive(Subcommand, Debug, Clone)]
pub(crate) enum NodeCommand {
    /// Run the Neo N3 node daemon (default when no subcommand is given).
    Run {
        /// Optional built-in profile (`mainnet` or `testnet`) for zero-config startup.
        #[arg(long, value_name = "NETWORK")]
        network: Option<String>,
    },
    /// Generate a minimal role-tailored TOML config override.
    Init {
        /// Node profile role (`full`, `rpc`, `validator`, `archive`, or `dev`).
        #[arg(long, default_value = "full", value_name = "ROLE")]
        role: String,
        /// Optional destination path (prints to stdout when omitted).
        #[arg(long, value_name = "PATH")]
        output: Option<PathBuf>,
    },
    /// Run read-only local health diagnostics (clock, storage layout, mmap limits).
    Doctor {
        /// Automatically repair recoverable torn JSONL tails (never touches consensus watermarks).
        #[arg(long, default_value_t = false)]
        repair: bool,
    },
    /// Decode a Neo N3 identifier (`N...`, `0x` hex, or LE Base64).
    DecodeId {
        /// Identifier value to decode.
        id: String,
    },
    /// Export blocks in inclusive height range `START..=END` to a `.acc` file.
    ExportAcc {
        /// Output `.acc` file path.
        #[arg(long, value_name = "PATH")]
        output: PathBuf,
        /// Inclusive height range `START..=END` (e.g. `0..=1000`).
        #[arg(long, value_name = "START..=END")]
        range: String,
    },
    /// Export an `NCSP v1` compact verifiable sync package (`.ncsp`).
    ExportNcsp {
        /// Output `.ncsp` file path.
        #[arg(long, value_name = "PATH")]
        output: PathBuf,
        /// Optional inclusive height range `START..=END` (defaults to `0..=tip`).
        #[arg(long, value_name = "START..=END")]
        range: Option<String>,
        /// Trailing blocks retained as residual traceable headers (defaults to `max_traceable_blocks`).
        #[arg(long, value_name = "BLOCKS")]
        traceable_window: Option<u32>,
        /// Interval between embedded `StateRoot` epoch anchors (`0` = tip only).
        #[arg(long, default_value_t = crate::sync::ncsp::DEFAULT_EPOCH_INTERVAL, value_name = "BLOCKS")]
        epoch_interval: u32,
        /// Zstd compression level (`1..=22`).
        #[arg(long, default_value_t = crate::sync::ncsp::DEFAULT_ZSTD_LEVEL, value_name = "LEVEL")]
        zstd_level: i32,
    },
    /// Verify and import an `NCSP v1` compact verifiable sync package (`.ncsp`).
    ImportNcsp {
        /// Input `.ncsp` file path.
        #[arg(long, value_name = "PATH")]
        input: PathBuf,
    },
    /// Stream live contract storage entries to JSONL or CSV.
    DumpStorage {
        /// Output file path.
        #[arg(long, value_name = "PATH")]
        output: PathBuf,
        /// Output format (`jsonl` or `csv`).
        #[arg(long, default_value = "jsonl", value_name = "FORMAT")]
        format: String,
        /// Optional contract ID filter (e.g. `-6` for GasToken).
        #[arg(long, allow_hyphen_values = true, value_name = "ID")]
        contract: Option<i32>,
    },
    /// Retired legacy migration flag (always fails closed; MDBX + StaticFiles is the sole backend).
    MigrateEngine {
        /// Retired source directory argument.
        #[arg(long, value_name = "SRC_DIR")]
        from: PathBuf,
        /// Destination MDBX directory.
        #[arg(long, value_name = "DST_DIR")]
        to: PathBuf,
    },
    /// Attach a lightweight terminal status dashboard to a running node's JSON-RPC endpoint.
    Tui {
        /// Node JSON-RPC URL.
        #[arg(long, default_value = "http://127.0.0.1:10332", value_name = "URL")]
        rpc: String,
        /// Refresh interval in milliseconds (minimum 200ms).
        #[arg(long, default_value_t = 1000, value_name = "MS")]
        interval_ms: u64,
        /// Print a single frame and exit cleanly (useful for scripts/SSH checks).
        #[arg(long)]
        once: bool,
    },
    /// Attach the terminal dashboard to a running node's JSON-RPC endpoint (alias for `tui`).
    Attach {
        /// Node JSON-RPC URL.
        #[arg(long, default_value = "http://127.0.0.1:10332", value_name = "URL")]
        rpc: String,
        /// Refresh interval in milliseconds (minimum 200ms).
        #[arg(long, default_value_t = 1000, value_name = "MS")]
        interval_ms: u64,
        /// Print a single frame and exit cleanly (useful for scripts/SSH checks).
        #[arg(long)]
        once: bool,
    },
    /// Run a read-only Model Context Protocol (MCP) JSON-RPC 2.0 server over `stdio`.
    Mcp {
        /// Node JSON-RPC URL backing live read-only status queries.
        #[arg(long, default_value = "http://127.0.0.1:10332", value_name = "URL")]
        rpc: String,
    },
    /// Database maintenance and offline inspection commands.
    Db {
        #[command(subcommand)]
        action: DbCommand,
    },
    /// State snapshot export, import, and zero-trust sync commands.
    Snapshot {
        #[command(subcommand)]
        action: SnapshotCommand,
    },
    /// Offline wallet inspection commands (NEP-6 `.json` and SQLite `.db3`).
    Wallet {
        #[command(subcommand)]
        action: WalletCommand,
    },
    /// Verify the SHA-256 hash chain integrity of a JSONL AI/admin audit log.
    VerifyAudit {
        /// Path to the JSONL audit log file.
        path: PathBuf,
    },
    /// Rebuild the MPT state trie from live plain contract storage (Staged Sync Stage 5).
    RebuildMpt {
        /// Persistent storage directory containing contract plain state.
        #[arg(long, value_name = "DIR")]
        storage: PathBuf,
        /// Storage backend (`mdbx` or `memory`).
        #[arg(long, default_value = "mdbx", value_name = "BACKEND")]
        backend: String,
        /// Explicit target block height (defaults to persisted `LedgerContract` current index).
        #[arg(long, value_name = "HEIGHT")]
        height: Option<u32>,
        /// Build a full historical hash-addressed trie (`0xf0`) instead of pruned path trie (`0xf1`).
        #[arg(long)]
        full_state: bool,
    },
    /// Stream and verify contract state from a neo-rs `Extension0` state-sync sidecar peer.
    SnapSync {
        /// Remote sidecar TCP address (`HOST:PORT`).
        #[arg(long, value_name = "ADDR")]
        peer: String,
        /// Trusted committee-signed StateRoot hash (`0x...` hex).
        #[arg(long, value_name = "ROOT_HASH")]
        root: String,
        /// Destination persistent storage directory.
        #[arg(long, value_name = "DIR")]
        storage: PathBuf,
        /// Storage backend (`mdbx` or `memory`).
        #[arg(long, default_value = "mdbx", value_name = "BACKEND")]
        backend: String,
        /// Entries requested per authenticated range-proof chunk.
        #[arg(long, default_value_t = 4096, value_name = "COUNT")]
        chunk_size: u32,
    },
    /// Safely prune sealed ColdLedgerOnly static history segments strictly below `keep_from_height`.
    PruneHistory {
        /// Persistent MDBX storage directory initialized with `NEO_MDBX_TIERING=cold_ledger_only`.
        #[arg(long, value_name = "DIR")]
        storage: PathBuf,
        /// Retain all historical segments whose indexed max block height is >= this value.
        #[arg(long, value_name = "HEIGHT")]
        keep_from_height: u32,
    },
    /// Export an archive MPT snapshot bundle (`manifest.json` + checksummed range chunks).
    SnapshotExport {
        /// Source archive persistent storage directory (opened read-only).
        #[arg(long, value_name = "DIR")]
        storage: PathBuf,
        /// Output directory receiving `manifest.json` and `chunk_NNNNNN.bin`.
        #[arg(long, value_name = "DIR")]
        out: PathBuf,
        /// Neo N3 network magic number recorded in the manifest (default: MainNet `860833102`).
        #[arg(long, default_value_t = 860_833_102, value_name = "MAGIC")]
        network_magic: u32,
        /// Block height of the archive `StateRoot` to export.
        #[arg(long, value_name = "HEIGHT")]
        root_index: u32,
        /// Archive `StateRoot` hash (`0x...` hex).
        #[arg(long, value_name = "ROOT_HASH")]
        root: String,
        /// Entries packed into each chunk frame.
        #[arg(long, default_value_t = 4096, value_name = "COUNT")]
        chunk_size: u32,
    },
    /// Verify and import an offline/NeoFS snapshot bundle against a trusted `(root_index, root)`.
    SnapshotImport {
        /// Directory containing `manifest.json` and `chunk_NNNNNN.bin`.
        #[arg(long, value_name = "DIR")]
        input: PathBuf,
        /// Destination persistent storage directory.
        #[arg(long, value_name = "DIR")]
        storage: PathBuf,
        /// Storage backend (`mdbx` or `memory`).
        #[arg(long, default_value = "mdbx", value_name = "BACKEND")]
        backend: String,
        /// Expected Neo N3 network magic number (default: MainNet `860833102`).
        #[arg(long, default_value_t = 860_833_102, value_name = "MAGIC")]
        network_magic: u32,
        /// Trusted committee-signed `StateRoot` block height.
        #[arg(long, value_name = "HEIGHT")]
        root_index: u32,
        /// Trusted committee-signed `StateRoot` hash (`0x...` hex).
        #[arg(long, value_name = "ROOT_HASH")]
        root: String,
    },
    /// Download and verify a zero-trust state snapshot bundle directly from a NeoFS container.
    NeofsSnapSync {
        /// NeoFS container ID (Base58) holding `manifest.json` and `SnapshotChunk` objects.
        #[arg(long, value_name = "CONTAINER_ID")]
        container: String,
        /// One or more NeoFS storage node gRPC endpoints (`grpc://HOST:PORT`).
        #[arg(long, required = true, value_name = "ENDPOINT")]
        address: Vec<String>,
        /// Destination persistent storage directory.
        #[arg(long, value_name = "DIR")]
        storage: PathBuf,
        /// Storage backend (`mdbx` or `memory`).
        #[arg(long, default_value = "mdbx", value_name = "BACKEND")]
        backend: String,
        /// Expected Neo N3 network magic number (default: MainNet `860833102`).
        #[arg(long, default_value_t = 860_833_102, value_name = "MAGIC")]
        network_magic: u32,
        /// Trusted committee-signed `StateRoot` block height.
        #[arg(long, value_name = "HEIGHT")]
        root_index: u32,
        /// Trusted committee-signed `StateRoot` hash (`0x...` hex).
        #[arg(long, value_name = "ROOT_HASH")]
        root: String,
        /// Concurrent NeoFS chunk download workers.
        #[arg(long, default_value_t = 8, value_name = "COUNT")]
        workers: usize,
    },
}

/// Grouped database maintenance subcommands (`neo-node db <ACTION>`).
#[derive(Subcommand, Debug, Clone)]
pub(crate) enum DbCommand {
    /// Export blocks in inclusive height range `START..=END` to a `.acc` file.
    ExportAcc {
        /// Output `.acc` file path.
        #[arg(long, value_name = "PATH")]
        output: PathBuf,
        /// Inclusive height range `START..=END` (e.g. `0..=1000`).
        #[arg(long, value_name = "START..=END")]
        range: String,
    },
    /// Export an `NCSP v1` compact verifiable sync package (`.ncsp`).
    ExportNcsp {
        /// Output `.ncsp` file path.
        #[arg(long, value_name = "PATH")]
        output: PathBuf,
        /// Optional inclusive height range `START..=END` (defaults to `0..=tip`).
        #[arg(long, value_name = "START..=END")]
        range: Option<String>,
        /// Trailing blocks retained as residual traceable headers (defaults to `max_traceable_blocks`).
        #[arg(long, value_name = "BLOCKS")]
        traceable_window: Option<u32>,
        /// Interval between embedded `StateRoot` epoch anchors (`0` = tip only).
        #[arg(long, default_value_t = crate::sync::ncsp::DEFAULT_EPOCH_INTERVAL, value_name = "BLOCKS")]
        epoch_interval: u32,
        /// Zstd compression level (`1..=22`).
        #[arg(long, default_value_t = crate::sync::ncsp::DEFAULT_ZSTD_LEVEL, value_name = "LEVEL")]
        zstd_level: i32,
    },
    /// Stream live contract storage entries to JSONL or CSV.
    DumpStorage {
        /// Output file path.
        #[arg(long, value_name = "PATH")]
        output: PathBuf,
        /// Output format (`jsonl` or `csv`).
        #[arg(long, default_value = "jsonl", value_name = "FORMAT")]
        format: String,
        /// Optional contract ID filter (e.g. `-6` for GasToken).
        #[arg(long, allow_hyphen_values = true, value_name = "ID")]
        contract: Option<i32>,
    },
    /// Retired legacy migration flag (always fails closed; MDBX + StaticFiles is the sole backend).
    MigrateEngine {
        /// Retired source directory argument.
        #[arg(long, value_name = "SRC_DIR")]
        from: PathBuf,
        /// Destination MDBX directory.
        #[arg(long, value_name = "DST_DIR")]
        to: PathBuf,
    },
    /// Rebuild the MPT state trie from live plain contract storage (Staged Sync Stage 5).
    RebuildMpt {
        /// Persistent storage directory containing contract plain state.
        #[arg(long, value_name = "DIR")]
        storage: PathBuf,
        /// Storage backend (`mdbx` or `memory`).
        #[arg(long, default_value = "mdbx", value_name = "BACKEND")]
        backend: String,
        /// Explicit target block height (defaults to persisted `LedgerContract` current index).
        #[arg(long, value_name = "HEIGHT")]
        height: Option<u32>,
        /// Build a full historical hash-addressed trie (`0xf0`) instead of pruned path trie (`0xf1`).
        #[arg(long)]
        full_state: bool,
    },
    /// Safely prune sealed ColdLedgerOnly static history segments strictly below `keep_from_height`.
    PruneHistory {
        /// Persistent MDBX storage directory initialized with `NEO_MDBX_TIERING=cold_ledger_only`.
        #[arg(long, value_name = "DIR")]
        storage: PathBuf,
        /// Retain all historical segments whose indexed max block height is >= this value.
        #[arg(long, value_name = "HEIGHT")]
        keep_from_height: u32,
    },
    /// Create a consistent online MDBX backup with SHA-256 manifest checksums.
    Backup {
        /// New destination backup directory (must not exist).
        #[arg(long, value_name = "DIR")]
        target: PathBuf,
    },
    /// Verify a backup directory's manifest, `mdbx.dat`, and SHA-256 file checksums.
    VerifyBackup {
        /// Backup directory containing `BACKUP_MANIFEST`.
        #[arg(value_name = "DIR")]
        backup_dir: PathBuf,
    },
    /// Verify and restore a backup directory without regressing double-sign watermarks.
    Restore {
        /// Backup directory containing `BACKUP_MANIFEST`.
        #[arg(value_name = "DIR")]
        backup_dir: PathBuf,
        /// Optional root directory to restore every store under (`<ROOT>/<store>`).
        #[arg(long, value_name = "ROOT")]
        to: Option<PathBuf>,
        /// Validate and print the restore plan without modifying disk.
        #[arg(long)]
        dry_run: bool,
    },
}

/// Grouped state snapshot subcommands (`neo-node snapshot <ACTION>`).
#[derive(Subcommand, Debug, Clone)]
pub(crate) enum SnapshotCommand {
    /// Export an archive MPT snapshot bundle (`manifest.json` + checksummed range chunks).
    Export {
        /// Source archive persistent storage directory (opened read-only).
        #[arg(long, value_name = "DIR")]
        storage: PathBuf,
        /// Output directory receiving `manifest.json` and `chunk_NNNNNN.bin`.
        #[arg(long, value_name = "DIR")]
        out: PathBuf,
        /// Neo N3 network magic number recorded in the manifest (default: MainNet `860833102`).
        #[arg(long, default_value_t = 860_833_102, value_name = "MAGIC")]
        network_magic: u32,
        /// Block height of the archive `StateRoot` to export.
        #[arg(long, value_name = "HEIGHT")]
        root_index: u32,
        /// Archive `StateRoot` hash (`0x...` hex).
        #[arg(long, value_name = "ROOT_HASH")]
        root: String,
        /// Entries packed into each chunk frame.
        #[arg(long, default_value_t = 4096, value_name = "COUNT")]
        chunk_size: u32,
    },
    /// Verify and import an offline/NeoFS snapshot bundle against a trusted `(root_index, root)`.
    Import {
        /// Directory containing `manifest.json` and `chunk_NNNNNN.bin`.
        #[arg(long, value_name = "DIR")]
        input: PathBuf,
        /// Destination persistent storage directory.
        #[arg(long, value_name = "DIR")]
        storage: PathBuf,
        /// Storage backend (`mdbx` or `memory`).
        #[arg(long, default_value = "mdbx", value_name = "BACKEND")]
        backend: String,
        /// Expected Neo N3 network magic number (default: MainNet `860833102`).
        #[arg(long, default_value_t = 860_833_102, value_name = "MAGIC")]
        network_magic: u32,
        /// Trusted committee-signed `StateRoot` block height.
        #[arg(long, value_name = "HEIGHT")]
        root_index: u32,
        /// Trusted committee-signed `StateRoot` hash (`0x...` hex).
        #[arg(long, value_name = "ROOT_HASH")]
        root: String,
    },
    /// Stream and verify contract state from a neo-rs `Extension0` state-sync sidecar peer.
    SnapSync {
        /// Remote sidecar TCP address (`HOST:PORT`).
        #[arg(long, value_name = "ADDR")]
        peer: String,
        /// Trusted committee-signed StateRoot hash (`0x...` hex).
        #[arg(long, value_name = "ROOT_HASH")]
        root: String,
        /// Destination persistent storage directory.
        #[arg(long, value_name = "DIR")]
        storage: PathBuf,
        /// Storage backend (`mdbx` or `memory`).
        #[arg(long, default_value = "mdbx", value_name = "BACKEND")]
        backend: String,
        /// Entries requested per authenticated range-proof chunk.
        #[arg(long, default_value_t = 4096, value_name = "COUNT")]
        chunk_size: u32,
    },
    /// Download and verify a zero-trust state snapshot bundle directly from a NeoFS container.
    NeofsSync {
        /// NeoFS container ID (Base58) holding `manifest.json` and `SnapshotChunk` objects.
        #[arg(long, value_name = "CONTAINER_ID")]
        container: String,
        /// One or more NeoFS storage node gRPC endpoints (`grpc://HOST:PORT`).
        #[arg(long, required = true, value_name = "ENDPOINT")]
        address: Vec<String>,
        /// Destination persistent storage directory.
        #[arg(long, value_name = "DIR")]
        storage: PathBuf,
        /// Storage backend (`mdbx` or `memory`).
        #[arg(long, default_value = "mdbx", value_name = "BACKEND")]
        backend: String,
        /// Expected Neo N3 network magic number (default: MainNet `860833102`).
        #[arg(long, default_value_t = 860_833_102, value_name = "MAGIC")]
        network_magic: u32,
        /// Trusted committee-signed `StateRoot` block height.
        #[arg(long, value_name = "HEIGHT")]
        root_index: u32,
        /// Trusted committee-signed `StateRoot` hash (`0x...` hex).
        #[arg(long, value_name = "ROOT_HASH")]
        root: String,
        /// Concurrent NeoFS chunk download workers.
        #[arg(long, default_value_t = 8, value_name = "COUNT")]
        workers: usize,
    },
}

/// Grouped wallet inspection subcommands (`neo-node wallet <ACTION>`).
#[derive(Subcommand, Debug, Clone)]
pub(crate) enum WalletCommand {
    /// Inspect wallet metadata and account list offline (never prints private keys or secrets).
    Info {
        /// Path to the wallet file (`.json` NEP-6 or `.db3` SQLiteWallet).
        #[arg(long, value_name = "PATH")]
        path: PathBuf,
        /// Optional path to a file containing the wallet password. When omitted, checks
        /// `$CREDENTIALS_DIRECTORY/neo_wallet_password` and then `NEO_WALLET_PASSWORD`.
        #[arg(long, value_name = "PATH")]
        password_file: Option<PathBuf>,
    },
}

#[derive(Parser, Debug)]
#[command(
    name = "neo-node",
    about = "AI-driven Neo N3 blockchain full node",
    version
)]
pub(crate) struct NodeCli {
    /// Optional subcommand; when omitted, legacy top-level flags run directly.
    #[command(subcommand)]
    pub command: Option<NodeCommand>,

    /// Optional path to a TOML configuration override file.
    ///
    /// When omitted, the node boots directly from the built-in golden profile
    /// selected by `--network` (defaulting to `mainnet`).
    #[arg(long, short = 'c', env = "NEO_CONFIG", value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Built-in zero-config network profile (`mainnet` or `testnet`).
    #[arg(long, value_name = "NETWORK", env = "NEO_NETWORK")]
    pub network: Option<String>,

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

    /// Path to a file containing the RPC basic auth password (preferred over
    /// passing secrets on the command line). When unset, systemd
    /// `$CREDENTIALS_DIRECTORY/neo_rpc_pass` is checked automatically.
    #[arg(long, value_name = "PATH", help_heading = "RPC Server")]
    pub rpc_pass_file: Option<PathBuf>,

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

    /// Path to a file containing the RPC TLS certificate password (preferred
    /// over passing secrets on the command line). When unset, systemd
    /// `$CREDENTIALS_DIRECTORY/neo_rpc_tls_cert_password` is checked automatically.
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

    /// Verify and import an `NCSP v1` compact verifiable sync package (`.ncsp`) before networking.
    #[arg(
        long,
        value_name = "PATH",
        env = "NEO_IMPORT_NCSP",
        conflicts_with = "import_acc",
        help_heading = "Sync & Maintenance"
    )]
    pub import_ncsp: Option<PathBuf>,

    /// Export an `NCSP v1` compact verifiable sync package (`.ncsp`), then exit.
    #[arg(
        long,
        value_name = "PATH",
        conflicts_with_all = ["import_acc", "import_ncsp"],
        help_heading = "Sync & Maintenance"
    )]
    pub export_ncsp: Option<PathBuf>,

    /// Optional inclusive height range `START..=END` for `--export-ncsp` (defaults to `0..=tip`).
    #[arg(
        long,
        value_name = "START..=END",
        requires = "export_ncsp",
        help_heading = "Sync & Maintenance"
    )]
    pub export_ncsp_range: Option<String>,

    /// Trailing blocks preserved as residual traceable headers for `--export-ncsp`.
    #[arg(
        long,
        value_name = "BLOCKS",
        requires = "export_ncsp",
        help_heading = "Sync & Maintenance"
    )]
    pub export_ncsp_traceable_window: Option<u32>,

    /// Interval between embedded `StateRoot` epoch anchors for `--export-ncsp` (`0` = tip only).
    #[arg(
        long,
        value_name = "BLOCKS",
        default_value_t = crate::sync::ncsp::DEFAULT_EPOCH_INTERVAL,
        requires = "export_ncsp",
        help_heading = "Sync & Maintenance"
    )]
    pub export_ncsp_epoch_interval: u32,

    /// Zstd compression level (`1..=22`) for `--export-ncsp`.
    #[arg(
        long,
        value_name = "LEVEL",
        default_value_t = crate::sync::ncsp::DEFAULT_ZSTD_LEVEL,
        requires = "export_ncsp",
        help_heading = "Sync & Maintenance"
    )]
    pub export_ncsp_zstd_level: i32,

    /// Exit after finishing `--import-acc`, `--fast-sync`, `--fast-sync-url`, or `--neofs-sync` instead of starting the node.
    #[arg(long, help_heading = "Sync & Maintenance")]
    pub import_only: bool,

    /// Copy every open store into a consistent backup directory, then exit.
    ///
    /// Each store is flushed and checkpointed by its provider (`MDBX`).
    /// MDBX + StaticFiles), so the copy is a point in time rather than a
    /// raw file copy of a live store. The directory must not exist.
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
    /// nothing. It covers the chain store only and supports MDBX / hybrid.
    /// hybrid backends.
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

    /// Enable the constitutionally clamped local autonomous self-healing SRE runtime (`ai-diagnostics` feature).
    #[arg(long, default_value_t = false, help_heading = "Sync & Maintenance")]
    pub autopilot: bool,

    /// Maximum consecutive crash restarts permitted by `--supervise` before circuit-breaking.
    #[arg(long, default_value_t = crate::ops::supervisor::DEFAULT_MAX_CRASH_RESTARTS, help_heading = "Sync & Maintenance")]
    pub max_crash_restarts: u32,

    /// Generate a minimal role-tailored TOML config override (`full`, `rpc`, `validator`, `archive`, `dev`), then exit.
    #[arg(
        long,
        value_name = "ROLE",
        conflicts_with = "import_acc",
        help_heading = "Sync & Maintenance"
    )]
    pub init_config: Option<String>,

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

    /// Bootstrap the chain from an NGD data package (or `--fast-sync-url`) before networking.
    ///
    /// Equivalent to `[fast_sync] enabled = true` in the profile: when
    /// `--fast-sync-url` is omitted, downloads the smallest matching package
    /// (`chain.0.acc.zip` or tail increment) from the official NGD sync
    /// catalog using multi-connection HTTP `Range` requests with resume and
    /// MD5 verification, imports it through the accelerated importer, and then
    /// joins the network for the tail sync. An explicit `--import-acc` path
    /// takes precedence.
    #[arg(long, env = "NEO_FAST_SYNC", help_heading = "Sync & Maintenance")]
    pub fast_sync: bool,

    /// Optional custom download URL for fast sync (`.acc.zip`, `.acc`, or NGD-compatible `.json` catalog).
    ///
    /// Passing this flag automatically enables fast sync. Leave unset to
    /// download the official package from NGD (`https://sync.ngd.network/config.json`).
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

    /// Path to a file containing the NEP-6 wallet password (preferred over
    /// passing secrets on the command line). When unset, systemd
    /// `$CREDENTIALS_DIRECTORY/neo_wallet_password` is checked automatically.
    #[arg(long, value_name = "PATH", help_heading = "Security & Signers")]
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

impl NodeCli {
    /// Maps optional [`NodeCommand`] subcommands onto the flat CLI fields so
    /// subcommands and legacy top-level flags share one exact execution path.
    pub(crate) fn normalize_subcommand(&mut self) {
        let Some(command) = self.command.take() else {
            return;
        };
        match command {
            NodeCommand::Run { network } => {
                if network.is_some() {
                    self.network = network;
                }
            }
            NodeCommand::Init { role, output } => {
                self.init_config = Some(role);
                self.init_output = output;
            }
            NodeCommand::Doctor { repair } => {
                self.doctor = true;
                self.doctor_repair = repair;
            }
            NodeCommand::DecodeId { id } => self.decode_id = Some(id),
            NodeCommand::ExportAcc { output, range } => {
                self.export_acc = Some(output);
                self.export_range = Some(range);
            }
            NodeCommand::ExportNcsp {
                output,
                range,
                traceable_window,
                epoch_interval,
                zstd_level,
            } => {
                self.export_ncsp = Some(output);
                self.export_ncsp_range = range;
                self.export_ncsp_traceable_window = traceable_window;
                self.export_ncsp_epoch_interval = epoch_interval;
                self.export_ncsp_zstd_level = zstd_level;
            }
            NodeCommand::ImportNcsp { input } => {
                self.import_ncsp = Some(input);
            }
            NodeCommand::DumpStorage {
                output,
                format,
                contract,
            } => {
                self.dump_storage = Some(output);
                self.dump_format = format;
                self.dump_contract = contract;
            }
            NodeCommand::MigrateEngine { from, to } => {
                self.migrate_engine_from = Some(from);
                self.migrate_engine_to = Some(to);
            }
            NodeCommand::Tui {
                rpc,
                interval_ms,
                once,
            }
            | NodeCommand::Attach {
                rpc,
                interval_ms,
                once,
            } => {
                self.tui_rpc = Some(rpc);
                self.tui_interval_ms = interval_ms;
                self.tui_once = once;
            }
            NodeCommand::Mcp { rpc } => {
                self.mcp_rpc = Some(rpc);
            }
            NodeCommand::Db { action } => match action {
                DbCommand::ExportAcc { output, range } => {
                    self.export_acc = Some(output);
                    self.export_range = Some(range);
                }
                DbCommand::ExportNcsp {
                    output,
                    range,
                    traceable_window,
                    epoch_interval,
                    zstd_level,
                } => {
                    self.export_ncsp = Some(output);
                    self.export_ncsp_range = range;
                    self.export_ncsp_traceable_window = traceable_window;
                    self.export_ncsp_epoch_interval = epoch_interval;
                    self.export_ncsp_zstd_level = zstd_level;
                }
                DbCommand::DumpStorage {
                    output,
                    format,
                    contract,
                } => {
                    self.dump_storage = Some(output);
                    self.dump_format = format;
                    self.dump_contract = contract;
                }
                DbCommand::MigrateEngine { from, to } => {
                    self.migrate_engine_from = Some(from);
                    self.migrate_engine_to = Some(to);
                }
                DbCommand::RebuildMpt {
                    storage,
                    backend,
                    height,
                    full_state,
                } => {
                    self.rebuild_mpt = true;
                    self.storage = Some(storage);
                    self.backend = Some(backend);
                    self.rebuild_mpt_height = height;
                    self.rebuild_mpt_full_state = full_state;
                }
                DbCommand::PruneHistory {
                    storage,
                    keep_from_height,
                } => {
                    self.storage = Some(storage);
                    self.backend = Some("mdbx".to_string());
                    self.prune_history_keep_from = Some(keep_from_height);
                }
                DbCommand::Backup { target } => {
                    self.backup_dir = Some(target);
                }
                DbCommand::VerifyBackup { backup_dir } => {
                    self.verify_backup_dir = Some(backup_dir);
                }
                DbCommand::Restore {
                    backup_dir,
                    to,
                    dry_run,
                } => {
                    self.restore_backup_dir = Some(backup_dir);
                    self.restore_backup_to = to;
                    self.restore_backup_dry_run = dry_run;
                }
            },
            NodeCommand::Snapshot { action } => match action {
                SnapshotCommand::Export {
                    storage,
                    out,
                    network_magic,
                    root_index,
                    root,
                    chunk_size,
                } => {
                    self.storage = Some(storage);
                    self.snapshot_export_dir = Some(out);
                    self.snapshot_network_magic = network_magic;
                    self.snapshot_root_index = Some(root_index);
                    self.snapshot_root_hash = Some(root);
                    self.snap_sync_chunk_size = chunk_size;
                }
                SnapshotCommand::Import {
                    input,
                    storage,
                    backend,
                    network_magic,
                    root_index,
                    root,
                } => {
                    self.snapshot_import_dir = Some(input);
                    self.storage = Some(storage);
                    self.backend = Some(backend);
                    self.snapshot_network_magic = network_magic;
                    self.snapshot_root_index = Some(root_index);
                    self.snapshot_root_hash = Some(root);
                }
                SnapshotCommand::SnapSync {
                    peer,
                    root,
                    storage,
                    backend,
                    chunk_size,
                } => {
                    self.snap_sync_peer = Some(peer);
                    self.snap_sync_root = Some(root);
                    self.storage = Some(storage);
                    self.backend = Some(backend);
                    self.snap_sync_chunk_size = chunk_size;
                }
                SnapshotCommand::NeofsSync {
                    container,
                    address,
                    storage,
                    backend,
                    network_magic,
                    root_index,
                    root,
                    workers,
                } => {
                    self.neofs_snap_container = Some(container);
                    self.neofs_snap_addresses = address;
                    self.storage = Some(storage);
                    self.backend = Some(backend);
                    self.snapshot_network_magic = network_magic;
                    self.snapshot_root_index = Some(root_index);
                    self.snapshot_root_hash = Some(root);
                    self.neofs_snap_workers = workers;
                }
            },
            NodeCommand::VerifyAudit { path } => {
                self.verify_audit = Some(path);
            }
            NodeCommand::Wallet { action } => match action {
                WalletCommand::Info {
                    path,
                    password_file,
                } => {
                    self.wallet_info_path = Some(path);
                    if password_file.is_some() {
                        self.wallet_password_file = password_file;
                    }
                }
            },
            NodeCommand::RebuildMpt {
                storage,
                backend,
                height,
                full_state,
            } => {
                self.rebuild_mpt = true;
                self.storage = Some(storage);
                self.backend = Some(backend);
                self.rebuild_mpt_height = height;
                self.rebuild_mpt_full_state = full_state;
            }
            NodeCommand::SnapSync {
                peer,
                root,
                storage,
                backend,
                chunk_size,
            } => {
                self.snap_sync_peer = Some(peer);
                self.snap_sync_root = Some(root);
                self.storage = Some(storage);
                self.backend = Some(backend);
                self.snap_sync_chunk_size = chunk_size;
            }
            NodeCommand::PruneHistory {
                storage,
                keep_from_height,
            } => {
                self.storage = Some(storage);
                self.backend = Some("mdbx".to_string());
                self.prune_history_keep_from = Some(keep_from_height);
            }
            NodeCommand::SnapshotExport {
                storage,
                out,
                network_magic,
                root_index,
                root,
                chunk_size,
            } => {
                self.storage = Some(storage);
                self.snapshot_export_dir = Some(out);
                self.snapshot_network_magic = network_magic;
                self.snapshot_root_index = Some(root_index);
                self.snapshot_root_hash = Some(root);
                self.snap_sync_chunk_size = chunk_size;
            }
            NodeCommand::SnapshotImport {
                input,
                storage,
                backend,
                network_magic,
                root_index,
                root,
            } => {
                self.snapshot_import_dir = Some(input);
                self.storage = Some(storage);
                self.backend = Some(backend);
                self.snapshot_network_magic = network_magic;
                self.snapshot_root_index = Some(root_index);
                self.snapshot_root_hash = Some(root);
            }
            NodeCommand::NeofsSnapSync {
                container,
                address,
                storage,
                backend,
                network_magic,
                root_index,
                root,
                workers,
            } => {
                self.neofs_snap_container = Some(container);
                self.neofs_snap_addresses = address;
                self.storage = Some(storage);
                self.backend = Some(backend);
                self.snapshot_network_magic = network_magic;
                self.snapshot_root_index = Some(root_index);
                self.snapshot_root_hash = Some(root);
                self.neofs_snap_workers = workers;
            }
        }
    }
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
}
