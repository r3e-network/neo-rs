//! Subcommand enums for `neo-node`.

use clap::Subcommand;
use neo_system::snapshot_history::SnapshotIndex;
use std::path::PathBuf;

pub(super) const NCSP_POLICY_HELP: &str = "Trusted local NCSP v4 JSON policy. Requires \
    --trust-ncsp-indexes, --trusted-state-root and --ncsp-package-sha256 (use --expect-sha256 \
    for ncsp inspect) or their TOML equivalents. Only pinned_checkpoint can authorize an unsigned state root.";

/// Local observation mode. No node configuration or listeners are needed.
#[derive(clap::Args, Debug, Clone, Eq, PartialEq)]
pub(crate) struct SyncStatusArgs {
    /// Existing ledger directory used by the node.
    #[arg(long = "storage", value_name = "LEDGER_DIR")]
    pub ledger_dir: PathBuf,
    /// Print one JSON object per observation, including age and staleness.
    #[arg(long)]
    pub json: bool,
    /// Watch for new observations and staleness changes until Ctrl+C.
    #[arg(long)]
    pub follow: bool,
}

/// Optional modern subcommand interface (all legacy top-level flags remain supported).
#[derive(Subcommand, Debug, Clone)]
pub(crate) enum NodeCommand {
    /// Run an isolated local N3 network with 1, 4 or 7 validators.
    #[command(visible_alias = "localnet")]
    Devnet(crate::ops::devnet::DevnetArgs),
    /// Initialize a local MCP client and owner-only credentials.
    #[cfg(all(feature = "mcp", feature = "admin"))]
    Agent {
        #[command(subcommand)]
        action: crate::mcp_stdio::bootstrap::Action,
    },
    /// Plan, install and operate an operating-system service for this node.
    Service {
        #[command(subcommand)]
        action: crate::ops::service::Action,
    },
    /// Read the last local sync progress sample without starting a node.
    SyncStatus(SyncStatusArgs),
    /// Run the Neo N3 node daemon (default when no subcommand is given).
    Run {
        /// Deployment profile for the node.
        #[arg(long, value_enum, ignore_case = true)]
        role: Option<crate::config::NodeRole>,
        /// Compressed N3 public key for election or designation.
        #[arg(long, value_name = "HEX")]
        role_public_key: Option<String>,
        /// Optional built-in profile (`mainnet` or `testnet`) for zero-config startup.
        #[arg(long, value_name = "NETWORK")]
        network: Option<String>,
        /// Network magic for the selected deployment.
        #[arg(long, value_name = "MAGIC")]
        network_magic: Option<u32>,
        /// Optional path to a TOML configuration override file.
        #[arg(long, short = 'c', value_name = "PATH")]
        config: Option<PathBuf>,
        /// Overrides the configured storage path.
        #[arg(long, value_name = "PATH")]
        storage: Option<PathBuf>,
        /// Overrides the storage backend (`memory`, `mdbx`, `hybrid`).
        #[arg(long, value_name = "BACKEND")]
        backend: Option<String>,
        /// Require indexed NCSP v4 signed by the operator key in NEO_NCSP_ML_DSA_PUBKEY.
        #[arg(long)]
        trust_ncsp_indexes: bool,
        /// Pin the exact v4 package_sha256 from ncsp inspect. Requires explicit index trust.
        #[arg(long, value_name = "HEX", value_parser = crate::config::parse_ncsp_package_sha256)]
        ncsp_package_sha256: Option<[u8; 32]>,
        #[arg(long, value_name = "FILE", help = NCSP_POLICY_HELP)]
        ncsp_policy: Option<PathBuf>,
        /// Trusted NCSP state root at the package tip. Must match the profile pin.
        #[arg(long, value_name = "HEIGHT:ROOT")]
        trusted_state_root: Option<String>,
        /// Overrides the health/metrics HTTP port.
        #[arg(long, value_name = "PORT")]
        health_port: Option<u16>,
        /// Fail /healthz when header or indexer lag exceeds this many blocks (0 disables).
        #[arg(long, value_name = "BLOCKS")]
        health_max_header_lag: Option<u32>,
        /// Fail /healthz when connected P2P peers drop below this quorum (0 disables).
        #[arg(long, value_name = "PEERS")]
        health_min_peers: Option<u32>,
        /// Fail /healthz when latest block age or host NTP skew exceeds this many seconds (0 disables).
        #[arg(long, value_name = "SECONDS")]
        health_max_block_age_secs: Option<u64>,
        /// Graceful load-balancer drain seconds on SIGTERM before closing RPC listeners (0 disables).
        #[arg(long, value_name = "SECONDS")]
        shutdown_drain_secs: Option<u64>,
        /// Restart the node after crashes under a parent watchdog.
        #[arg(long)]
        supervise: bool,
        /// Directory holding staged upgrade plans and rollback backups (`neo-node upgrade`).
        #[arg(long, value_name = "PATH")]
        upgrade_dir: Option<PathBuf>,
        /// Override RPC basic auth username.
        #[arg(long, value_name = "USER")]
        rpc_user: Option<String>,
        /// Path to a file containing the RPC basic auth password.
        #[arg(long, value_name = "PATH")]
        rpc_pass_file: Option<PathBuf>,
        /// Override RPC allowed peer IP addresses or CIDR ranges (comma-separated).
        #[arg(long, value_delimiter = ',', value_name = "IP_OR_CIDR")]
        rpc_allowed_ips: Vec<String>,
        /// Apply hardened RPC defaults (auth required, CORS disabled, wallet & relay disabled).
        #[arg(long, conflicts_with = "rpc_exchange", default_value_t = false)]
        rpc_hardened: bool,
        /// Apply exchange custody RPC defaults (zero-wallet hardened mode keeping sendrawtransaction enabled).
        #[arg(long, conflicts_with = "rpc_hardened", default_value_t = false)]
        rpc_exchange: bool,
        /// Validate configuration and exit without starting the node.
        #[arg(long, default_value_t = false)]
        check_config: bool,
    },
    /// Generate a minimal role-tailored TOML config override.
    Init {
        /// Deployment profile for the template.
        #[arg(long, value_enum, ignore_case = true)]
        role: Option<crate::config::NodeRole>,
        /// Optional destination path (prints to stdout when omitted).
        #[arg(long, value_name = "PATH")]
        output: Option<PathBuf>,
    },
    /// List deployment roles, the services they start and the prerequisites.
    Roles,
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
    /// Export an NCSP package (v3 by default, v4 with --indexes).
    ExportNcsp {
        /// Output `.ncsp` file path.
        #[arg(long, value_name = "PATH")]
        output: PathBuf,
        /// Include available history and enabled indexes at the tip.
        /// A known compact source retains its history limits.
        #[arg(long, alias = "export-ncsp-indexes", conflicts_with_all = ["range", "traceable_window", "cutoff_storage", "tokens_storage"])]
        indexes: bool,
        /// Optional inclusive height range `0..=TIP` (defaults to `0..=tip`).
        #[arg(long, value_name = "START..=END")]
        range: Option<String>,
        /// Trailing blocks retained in the cutoff anchor window (defaults to `MaxTraceableBlocks`).
        #[arg(long, value_name = "BLOCKS")]
        traceable_window: Option<u32>,
        /// Optional cutoff storage directory for two-store stateful tail export (`cutoff+1..=tip`).
        #[arg(long, value_name = "PATH")]
        cutoff_storage: Option<String>,
        /// Optional `TokensTracker` storage directory for Section 6 non-native holder hints.
        #[arg(long, value_name = "PATH")]
        tokens_storage: Option<String>,
        /// Zstd compression level (`1..=22`).
        #[arg(long, default_value_t = crate::sync::ncsp::DEFAULT_ZSTD_LEVEL, value_name = "LEVEL")]
        zstd_level: i32,
    },
    /// Verify and import an NCSP package (v3 by default).
    ImportNcsp {
        /// Input `.ncsp` file path.
        #[arg(long, value_name = "PATH")]
        input: PathBuf,
        /// Require indexed NCSP v4 signed by the operator key in NEO_NCSP_ML_DSA_PUBKEY.
        #[arg(long, alias = "trust-ncsp-indexes")]
        trust_indexes: bool,
        /// Pin the exact v4 package_sha256 from ncsp inspect. Requires explicit index trust.
        #[arg(long, value_name = "HEX", value_parser = crate::config::parse_ncsp_package_sha256)]
        ncsp_package_sha256: Option<[u8; 32]>,
        #[arg(long, value_name = "FILE", help = NCSP_POLICY_HELP)]
        ncsp_policy: Option<PathBuf>,
        /// Trusted NCSP state root at the package tip. Must match the profile pin.
        #[arg(long, value_name = "HEIGHT:ROOT")]
        trusted_state_root: Option<String>,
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
    /// Connect an MCP client over stdio to local Agent tools or a read-only RPC snapshot.
    Mcp {
        /// Node JSON-RPC URL backing live read-only status queries.
        #[arg(long, default_value = "http://127.0.0.1:10332", value_name = "URL")]
        rpc: String,
        /// Local --agent MCP endpoint, e.g. http://127.0.0.1:49342/mcp.
        #[arg(
            long,
            conflicts_with = "rpc",
            requires = "token_file",
            value_name = "URL"
        )]
        agent_url: Option<String>,
        /// Read-only or control token file for --agent-url. Never pass a raw token.
        #[arg(long, requires = "agent_url", value_name = "PATH")]
        token_file: Option<PathBuf>,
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
    /// Manage NCSP signatures, inspect packages, or stage a signed indexed snapshot.
    Ncsp {
        #[command(subcommand)]
        action: NcspCommand,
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
        /// Independently authenticated `StateRoot` hash (`0x...` hex).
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
        /// Independently authenticated `StateRoot` block height.
        #[arg(long, value_name = "HEIGHT")]
        root_index: u32,
        /// Independently authenticated `StateRoot` hash (`0x...` hex).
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
        /// Independently authenticated `StateRoot` block height.
        #[arg(long, value_name = "HEIGHT")]
        root_index: u32,
        /// Independently authenticated `StateRoot` hash (`0x...` hex).
        #[arg(long, value_name = "ROOT_HASH")]
        root: String,
        /// Concurrent NeoFS chunk download workers.
        #[arg(long, default_value_t = 8, value_name = "COUNT")]
        workers: usize,
    },
    /// Check, stage, apply, or roll back `neo-node` binary upgrades with SHA-256 verification.
    Upgrade {
        #[command(subcommand)]
        action: UpgradeCommand,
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
    /// Export an NCSP package (v3 by default, v4 with --indexes).
    ExportNcsp {
        /// Output `.ncsp` file path.
        #[arg(long, value_name = "PATH")]
        output: PathBuf,
        /// Include available history and enabled indexes at the tip.
        /// A known compact source retains its history limits.
        #[arg(long, alias = "export-ncsp-indexes", conflicts_with_all = ["range", "traceable_window", "cutoff_storage", "tokens_storage"])]
        indexes: bool,
        /// Optional inclusive height range `0..=TIP` (defaults to `0..=tip`).
        #[arg(long, value_name = "START..=END")]
        range: Option<String>,
        /// Trailing blocks retained in the cutoff anchor window (defaults to `MaxTraceableBlocks`).
        #[arg(long, value_name = "BLOCKS")]
        traceable_window: Option<u32>,
        /// Optional cutoff storage directory for two-store stateful tail export (`cutoff+1..=tip`).
        #[arg(long, value_name = "PATH")]
        cutoff_storage: Option<String>,
        /// Optional `TokensTracker` storage directory for Section 6 non-native holder hints.
        #[arg(long, value_name = "PATH")]
        tokens_storage: Option<String>,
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
        /// Independently authenticated `StateRoot` block height.
        #[arg(long, value_name = "HEIGHT")]
        root_index: u32,
        /// Independently authenticated `StateRoot` hash (`0x...` hex).
        #[arg(long, value_name = "ROOT_HASH")]
        root: String,
    },
    /// Stream and verify contract state from a neo-rs `Extension0` state-sync sidecar peer.
    SnapSync {
        /// Remote sidecar TCP address (`HOST:PORT`).
        #[arg(long, value_name = "ADDR")]
        peer: String,
        /// Independently authenticated `StateRoot` hash (`0x...` hex).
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
        /// Independently authenticated `StateRoot` block height.
        #[arg(long, value_name = "HEIGHT")]
        root_index: u32,
        /// Independently authenticated `StateRoot` hash (`0x...` hex).
        #[arg(long, value_name = "ROOT_HASH")]
        root: String,
        /// Concurrent NeoFS chunk download workers.
        #[arg(long, default_value_t = 8, value_name = "COUNT")]
        workers: usize,
    },
}

/// Independent pins for a file and its decoded contents. A physical pin
/// does not select a network or imply trust in indexes for import.
#[derive(clap::Args, Debug, Clone, Default)]
pub(crate) struct InspectPins {
    /// Require this independently obtained logical snapshot ID.
    #[arg(long, value_name = "SHA256")]
    pub expect_id: Option<String>,
    /// Require the exact signed file digest before decoding any state rows.
    #[arg(long, value_name = "SHA256", value_parser = crate::config::parse_ncsp_package_sha256)]
    pub expect_sha256: Option<[u8; 32]>,
    /// Independently authenticated block hash at the committed checkpoint height.
    #[arg(long, value_name = "0xHASH")]
    pub expect_block_hash: Option<String>,
    /// Write a local pinned_checkpoint policy without SP1. This can authorize
    /// an unsigned state root. Obtain --trusted-state-root and --expect-block-hash
    /// from a trusted full-replay node at the same height.
    #[arg(
        long, value_name = "NEW_PATH",
        // The CLI also requires an explicit root after merging both positions.
        requires_all = ["expect_block_hash", "expect_sha256"],
        conflicts_with_all = ["state_stream", "state_input"]
    )]
    pub write_checkpoint_policy: Option<PathBuf>,
    /// Match a nonempty signed section against an independently approved digest.
    /// Repeat for application_logs, tokens_tracker and/or state_reads.
    #[arg(long, value_name = "NAME=SHA256", value_parser = parse_index_pin)]
    pub expect_index: Vec<(SnapshotIndex, String)>,
}

fn parse_index_pin(raw: &str) -> Result<(SnapshotIndex, String), &'static str> {
    let (name, hash) = raw.split_once('=').ok_or("expected NAME=SHA256")?;
    let index = serde_json::from_value(serde_json::Value::String(name.to_owned()))
        .map_err(|_| "expected application_logs, tokens_tracker or state_reads")?;
    crate::config::parse_ncsp_package_sha256(hash)
        .map_err(|_| "expected 64 hexadecimal digits for the index SHA-256")?;
    Ok((index, hash.to_ascii_lowercase()))
}

/// Explicit offline receiver settings for NCSP inspection and staging.
/// Never inherit the running node's environment as a deployment target.
#[derive(clap::Args, Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct InspectTarget {
    // The CLI builder adds --role at each command depth and merges explicit values.
    #[arg(skip)]
    pub role: Option<crate::config::NodeRole>,
    /// Compare against the receiver's TOML profile without starting its services.
    #[arg(long, short = 'c', value_name = "PATH")]
    pub config: Option<PathBuf>,
    /// Compare against a built-in network profile (mainnet or testnet).
    #[arg(long, value_name = "NETWORK")]
    pub network: Option<String>,
    /// Network magic override, subject to the same role and committee constraints as startup.
    #[arg(long)]
    pub network_magic: Option<u32>,
    /// Check that the checkpoint matches this independently pinned height and root.
    #[arg(long, value_name = "HEIGHT:ROOT")]
    pub trusted_state_root: Option<String>,
    /// Trust operator-signed indexes for this receiver. Required for a policy or staging.
    #[arg(long)]
    pub trust_ncsp_indexes: bool,
    /// Local NCSP v4 JSON policy. Requires explicit index trust, a trusted state root
    /// and a file SHA-256 pin from flags or TOML. Inspection uses --expect-sha256
    /// and checks the policy without running a proof verifier.
    #[arg(long, value_name = "FILE")]
    pub ncsp_policy: Option<PathBuf>,
    /// Require historical trie nodes, as with --state-root-full-state at startup.
    #[arg(long)]
    pub state_root_full_state: bool,
    /// Receiver storage backend. Staging requires persistent MDBX.
    #[arg(long, value_name = "BACKEND")]
    pub backend: Option<String>,
}

#[derive(clap::Args, Debug, Clone)]
pub(crate) struct StageArgs {
    /// Signed indexed NCSP v4 package with an adjacent .sig and a pinned NEO_NCSP_ML_DSA_PUBKEY.
    #[arg(long, value_name = "PATH")]
    pub package: PathBuf,
    #[command(flatten)]
    pub target: InspectTarget,
    /// Empty MDBX destination. Specify explicitly or set the storage path in the receiver TOML.
    #[arg(long, value_name = "PATH")]
    pub storage: Option<PathBuf>,
    /// Require this exact package SHA-256 (64 hex digits). Required here or in the receiver TOML.
    #[arg(long, value_name = "HEX", value_parser = crate::config::parse_ncsp_package_sha256)]
    pub ncsp_package_sha256: Option<[u8; 32]>,
}

/// NCSP commands (`neo-node ncsp <ACTION>`).
#[derive(Subcommand, Debug, Clone)]
pub(crate) enum NcspCommand {
    /// Restore a signed indexed NCSP v4 package into an empty persistent MDBX target.
    ///
    /// Specify --storage explicitly when possible. An interrupted import can be retried
    /// in the same marked directory. Set --trust-ncsp-indexes and --ncsp-package-sha256
    /// on the command line or in TOML. Without a StateValidator witness, provide an
    /// independently verified --trusted-state-root and --ncsp-policy (pinned_checkpoint).
    /// With a StateValidator witness the policy is optional.
    ///
    /// Staging writes data without starting the node or reading a wallet. Check the
    /// receiver configuration and start the node separately after staging.
    Stage(Box<StageArgs>),
    /// Generate an `ML-DSA-65` signing key file.
    Keygen {
        /// Destination key file.
        #[arg(long, value_name = "PATH")]
        out: PathBuf,
        /// Optional password file used to encrypt the signing seed.
        #[arg(long, value_name = "PATH")]
        password_file: Option<PathBuf>,
        /// Overwrite an existing key file.
        #[arg(long, default_value_t = false)]
        force: bool,
    },
    /// Print the public key stored in a signing key file.
    Pubkey {
        /// Signing key file.
        #[arg(long, value_name = "PATH")]
        key: PathBuf,
        /// Optional password file for an encrypted signing key.
        #[arg(long, value_name = "PATH")]
        password_file: Option<PathBuf>,
    },
    /// Sign an `.ncsp` package and write `<package>.sig`.
    Sign {
        /// Signing key file.
        #[arg(long, value_name = "PATH")]
        key: PathBuf,
        /// Package to sign.
        #[arg(long, value_name = "PATH")]
        package: PathBuf,
        /// Optional password file for an encrypted signing key.
        #[arg(long, value_name = "PATH")]
        password_file: Option<PathBuf>,
        /// Signature output path. Defaults to `<package>.sig`.
        #[arg(long, value_name = "PATH")]
        output: Option<PathBuf>,
    },
    /// Verify a detached package signature against a pinned public key.
    Verify {
        /// Package to verify.
        #[arg(long, value_name = "PATH")]
        package: PathBuf,
        /// Optional signature path. Defaults to `<package>.sig`.
        #[arg(long, value_name = "PATH")]
        sig: Option<PathBuf>,
        /// Optional 3,904-character public key hex. Defaults to `NEO_NCSP_ML_DSA_PUBKEY`.
        #[arg(long, value_name = "HEX")]
        pubkey: Option<String>,
    },
    /// Inspect signed v4 records offline. Add --role or --config to check recipient requirements.
    /// Does not verify consensus or replay execution.
    Inspect {
        /// Signed indexed NCSP v4 package.
        #[arg(long, value_name = "PATH")]
        package: PathBuf,
        /// Detached signature. Defaults to `<package>.sig`.
        #[arg(long, value_name = "PATH")]
        sig: Option<PathBuf>,
        /// Explicit operator public key. Defaults to NEO_NCSP_ML_DSA_PUBKEY.
        #[arg(long, value_name = "HEX")]
        pubkey: Option<String>,
        #[command(flatten)]
        pins: InspectPins,
        /// Write a new NCSI proof input for up to 8192 complete state rows (8 MiB).
        #[arg(long, value_name = "NEW_PATH")]
        state_input: Option<PathBuf>,
        /// Stream all contract rows to a new NCSR v1 file for offline sharding.
        #[arg(long, value_name = "NEW_PATH", conflicts_with = "state_input")]
        state_stream: Option<PathBuf>,
        #[command(flatten)]
        target: Box<InspectTarget>,
    },
    /// Sign a fast-sync catalog JSON file and write `<catalog>.sig`.
    SignCatalog {
        /// Signing key file.
        #[arg(long, value_name = "PATH")]
        key: PathBuf,
        /// Catalog JSON file.
        #[arg(long, value_name = "PATH")]
        catalog: PathBuf,
        /// Optional password file for an encrypted signing key.
        #[arg(long, value_name = "PATH")]
        password_file: Option<PathBuf>,
        /// Signature output path. Defaults to `<catalog>.sig`.
        #[arg(long, value_name = "PATH")]
        output: Option<PathBuf>,
    },
    /// Verify a detached catalog signature against a pinned public key.
    VerifyCatalog {
        /// Catalog JSON file.
        #[arg(long, value_name = "PATH")]
        catalog: PathBuf,
        /// Optional signature path. Defaults to `<catalog>.sig`.
        #[arg(long, value_name = "PATH")]
        sig: Option<PathBuf>,
        /// Optional 3,904-character public key hex. Defaults to `NEO_NCSP_ML_DSA_PUBKEY`.
        #[arg(long, value_name = "HEX")]
        pubkey: Option<String>,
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

/// Self-upgrade management subcommands (`neo-node upgrade <ACTION>`).
#[derive(Subcommand, Debug, Clone)]
pub(crate) enum UpgradeCommand {
    /// Check GitHub Releases for a newer `neo-node` version and compare storage schema.
    Check {
        /// GitHub repository (`owner/repo`).
        #[arg(long, default_value = crate::ops::upgrade::DEFAULT_UPGRADE_REPO, value_name = "OWNER/REPO")]
        repo: String,
        /// Optional persistent storage directory to inspect `neo_schema.json`.
        #[arg(long, value_name = "DIR")]
        storage: Option<PathBuf>,
        /// Emit machine-readable JSON output.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Download (or copy local), SHA-256 verify, and preflight-test an upgrade binary offline.
    Stage {
        /// Release tag to download (defaults to `latest`; ignored when `--binary` is used unless labeling).
        #[arg(long, value_name = "TAG")]
        version: Option<String>,
        /// Stage a locally built or air-gapped binary instead of downloading from GitHub.
        #[arg(long, value_name = "PATH")]
        binary: Option<PathBuf>,
        /// Optional expected lowercase/uppercase hex SHA-256 when staging a local `--binary`.
        #[arg(long, value_name = "HEX", requires = "binary")]
        sha256: Option<String>,
        /// Optional block height at which a supervised node automatically drains and swaps binaries.
        #[arg(long, value_name = "HEIGHT")]
        apply_at_height: Option<u32>,
        /// Optional TOML config file validated by the candidate with `--config <PATH> --check-config`.
        #[arg(long, value_name = "PATH")]
        config: Option<PathBuf>,
        /// Managed upgrade directory (defaults to `NEO_UPGRADE_DIR` or `~/.neo-node/upgrades`).
        #[arg(long, env = "NEO_UPGRADE_DIR", value_name = "DIR")]
        upgrade_dir: Option<PathBuf>,
        /// GitHub repository (`owner/repo`).
        #[arg(long, default_value = crate::ops::upgrade::DEFAULT_UPGRADE_REPO, value_name = "OWNER/REPO")]
        repo: String,
    },
    /// Atomically promote a staged upgrade binary into place (zero `ETXTBSY` on live Linux nodes).
    Apply {
        /// Managed upgrade directory (defaults to `NEO_UPGRADE_DIR` or `~/.neo-node/upgrades`).
        #[arg(long, env = "NEO_UPGRADE_DIR", value_name = "DIR")]
        upgrade_dir: Option<PathBuf>,
        /// Target executable path to replace (defaults to the running `neo-node` path).
        #[arg(long, value_name = "PATH")]
        install_path: Option<PathBuf>,
    },
    /// Atomically roll back to the verified previous known-good binary backup.
    Rollback {
        /// Managed upgrade directory (defaults to `NEO_UPGRADE_DIR` or `~/.neo-node/upgrades`).
        #[arg(long, env = "NEO_UPGRADE_DIR", value_name = "DIR")]
        upgrade_dir: Option<PathBuf>,
        /// Target executable path to restore (defaults to the running `neo-node` path).
        #[arg(long, value_name = "PATH")]
        install_path: Option<PathBuf>,
    },
    /// Show current version, staged upgrade plan, rollback backup, and storage schema status.
    Status {
        /// Managed upgrade directory (defaults to `NEO_UPGRADE_DIR` or `~/.neo-node/upgrades`).
        #[arg(long, env = "NEO_UPGRADE_DIR", value_name = "DIR")]
        upgrade_dir: Option<PathBuf>,
        /// Optional persistent storage directory to inspect `neo_schema.json`.
        #[arg(long, value_name = "DIR")]
        storage: Option<PathBuf>,
        /// Emit machine-readable JSON output.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
}
