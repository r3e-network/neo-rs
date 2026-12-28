//! Neo Node configuration section struct definitions.
//!
//! This module contains all config struct definitions used by the Neo N3 node.

use neo_keystore::signing::SignerServiceSection;
use neo_primitives::UnhandledExceptionPolicy;
#[cfg(feature = "ai-diagnostics")]
pub(crate) use neo_probe::ai_agent::DiagnosticsSection;
#[cfg(all(test, feature = "ai-diagnostics"))]
pub(crate) use neo_probe::ai_agent::ModelProviderSection;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::PathBuf;
use zeroize::Zeroizing;

/// Stub `[diagnostics]` TOML section used when `ai-diagnostics` is not compiled in,
/// allowing profiles with `enabled = false` to load while failing closed if `enabled = true`.
#[cfg(not(feature = "ai-diagnostics"))]
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct DiagnosticsSection {
    pub enabled: bool,
    #[serde(flatten)]
    _extra: std::collections::BTreeMap<String, toml::Value>,
}

/// Optional `[tee]` runtime configuration section (env vars take precedence).
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct TeeSection {
    /// Explicit TEE backend (`software`, `intel-sgx`, `intel-tdx`, `amd-sev-snp`,
    /// `aws-nitro`, `azure-confidential`, `gcp-confidential`, `arm-cca`).
    pub backend: Option<String>,
    /// Allow SGX simulation in release builds (never for production).
    pub allow_simulation: Option<bool>,
    /// Allow volatile ephemeral CVM session key bound into hardware quote report_data.
    pub allow_ephemeral_cvm_key: Option<bool>,
    /// Optional DER-encoded vendor root CA path for chain verification.
    pub root_ca_der_path: Option<String>,
    /// Optional DER-encoded AMD ASK intermediate certificate path.
    pub amd_ask_der_path: Option<String>,
    /// Optional DER-encoded AMD VCEK leaf certificate path.
    pub amd_vcek_der_path: Option<String>,
    /// Expected SGX MRENCLAVE hex pin.
    pub expected_mrenclave: Option<String>,
    /// Expected SGX MRSIGNER hex pin.
    pub expected_mrsigner: Option<String>,
    /// Minimum SGX ISV SVN.
    pub min_isv_svn: Option<String>,
}

/// Strictly opt-in encrypted-mempool privacy mode configuration.
///
/// With `enabled = false` (the default, or when the section is absent) the
/// node behaves exactly as before: no content-encryption engine is installed,
/// no privacy RPC endpoint is registered, and consensus keeps its existing
/// proposal path.
#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct PrivacySection {
    /// Master switch for privacy mode. Strictly opt-in; default off.
    pub enabled: bool,
    /// Content-encryption key encapsulation mode: `"ml_kem_768"` (default,
    /// NIST FIPS 203 post-quantum) or `"tee_sealed_key"`.
    pub encryption_mode: String,
    /// Epoch id bound to the configured keypair. Defaults to 1.
    pub committee_epoch_id: Option<u64>,
}

impl fmt::Debug for PrivacySection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PrivacySection")
            .field("enabled", &self.enabled)
            .field("encryption_mode", &self.encryption_mode)
            .field("committee_epoch_id", &self.committee_epoch_id)
            .finish()
    }
}

impl Default for PrivacySection {
    fn default() -> Self {
        Self {
            enabled: false,
            encryption_mode: "ml_kem_768".to_string(),
            committee_epoch_id: None,
        }
    }
}

/// High-level node configuration derived from the Neo CLI TOML files.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct NodeConfig {
    /// Optional deployment profile. A plain config keeps the legacy defaults.
    pub role: Option<super::NodeRole>,
    /// Public identity to observe on-chain. Never a private key or a wallet.
    pub role_public_key: Option<String>,
    /// Native NeoFS storage service, independent of the N3 sync client.
    pub neofs_node: Option<super::NeoFsNodeSection>,
    pub network: NetworkSection,
    pub p2p: P2PSection,
    pub storage: StorageSection,
    pub blockchain: BlockchainSection,
    /// Transaction execution engine selection. Defaults to the canonical VM.
    pub execution: ExecutionSection,
    pub rpc: RpcSection,
    pub application_logs: Option<ApplicationLogsSection>,
    pub state_reads: Option<StateReadsSection>,
    pub state_service: Option<StateServiceSection>,
    pub tokens_tracker: Option<TokensTrackerSection>,
    pub oracle_service: Option<OracleServiceSection>,
    pub dbft: Option<DbftSection>,
    pub logging: LoggingSection,
    pub unlock_wallet: UnlockWalletSection,
    pub contracts: ContractsSection,
    pub plugins: PluginsSection,
    /// Consensus configuration section
    pub consensus: Option<ConsensusSection>,
    /// Telemetry configuration section
    pub telemetry: Option<TelemetrySection>,
    /// Mempool configuration section
    pub mempool: Option<MempoolSection>,
    /// Unified signing service configuration.
    pub signer_service: Option<SignerServiceSection>,
    /// Capability-limited node diagnostics configuration.
    pub diagnostics: Option<DiagnosticsSection>,
    /// Strictly opt-in encrypted-mempool privacy mode configuration.
    pub privacy: Option<PrivacySection>,
    /// Optional TEE hardware/software backend configuration.
    pub tee: Option<TeeSection>,
    /// One-shot bootstrap from an NGD data package (see `fast_sync.rs`).
    pub fast_sync: FastSyncSection,
    /// One-shot bootstrap from a NeoFS archive container (see
    /// `neofs_sync.rs`; requires the `neofs-sync` build feature).
    pub neofs_sync: NeoFsSyncSection,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(try_from = "NetworkParameters")]
pub(crate) struct NetworkSection {
    pub network_type: Option<String>,
    pub network_magic: Option<u32>,
    pub private_committee: Option<(Vec<neo_cryptography::ECPoint>, u8)>,
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct NetworkParameters {
    #[serde(alias = "NetworkType")]
    network_type: Option<String>,
    #[serde(alias = "Network")]
    network_magic: Option<u32>,
    #[serde(alias = "StandbyCommittee")]
    standby_committee: Option<Vec<String>>,
    #[serde(alias = "ValidatorsCount")]
    validators_count: Option<u8>,
}

impl TryFrom<NetworkParameters> for NetworkSection {
    type Error = anyhow::Error;

    fn try_from(raw: NetworkParameters) -> Result<Self, Self::Error> {
        use anyhow::ensure;
        use neo_primitives::constants::{MAINNET_MAGIC, TESTNET_MAGIC};
        let mut section = Self {
            network_type: raw.network_type,
            network_magic: raw.network_magic,
            private_committee: None,
        };
        let Some(keys) = raw.standby_committee else {
            ensure!(
                raw.validators_count.is_none(),
                "validators_count requires standby_committee"
            );
            return Ok(section);
        };
        ensure!(
            section.network_type.as_deref().is_some_and(
                |s| s.eq_ignore_ascii_case("private") || s.eq_ignore_ascii_case("privatenet")
            ) && !matches!(
                section.network_magic,
                None | Some(0 | MAINNET_MAGIC | TESTNET_MAGIC)
            ),
            "standby_committee requires a private network_type and unique nonzero private network_magic"
        );
        ensure!(
            (1..=neo_consensus::MAX_VALIDATORS).contains(&keys.len()),
            "invalid private standby_committee size"
        );
        let validators = raw.validators_count.unwrap_or(u8::try_from(keys.len())?);
        ensure!(
            (1..=keys.len()).contains(&usize::from(validators)),
            "validators_count must be between one and the committee size"
        );
        let mut committee = Vec::with_capacity(keys.len());
        for key in keys {
            let point = super::role::parse_public_key(&key, "standby_committee")?;
            ensure!(
                !committee.contains(&point),
                "duplicate member in standby_committee"
            );
            committee.push(point);
        }
        section.private_committee = Some((committee, validators));
        Ok(section)
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct P2PSection {
    #[serde(alias = "Port", alias = "port")]
    pub listen_port: Option<u16>,
    /// Optional bind IP address (IPv4 or IPv6, e.g. `"0.0.0.0"` or `"::"`).
    #[serde(alias = "BindAddress", alias = "listen_address")]
    pub listen_address: Option<String>,
    #[serde(alias = "MinDesiredConnections")]
    pub min_desired_connections: Option<usize>,
    #[serde(alias = "MaxConnections")]
    pub max_connections: Option<usize>,
    #[serde(alias = "MaxConnectionsPerAddress")]
    pub max_connections_per_address: Option<usize>,
    #[serde(alias = "MaxKnownHashes")]
    pub max_known_hashes: Option<usize>,
    #[serde(alias = "BroadcastHistoryLimit")]
    pub broadcast_history_limit: Option<usize>,
    #[serde(alias = "EnableCompression")]
    pub enable_compression: Option<bool>,
    #[serde(alias = "SeedList")]
    pub seed_nodes: Vec<String>,
    /// Distinguish a deliberate empty list from omitted legacy network defaults.
    #[serde(skip)]
    pub seed_nodes_explicit: bool,
    /// File the ban list is written to on a clean shutdown (and right after an
    /// operator ban through the admin console) and read back before the node
    /// connects at the next start. Unset: bans do not outlive the process.
    pub ban_list_path: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct StorageSection {
    #[serde(alias = "Path", alias = "data_dir")]
    pub path: Option<String>,
    #[serde(alias = "Engine")]
    pub backend: Option<String>,
    #[serde(alias = "CacheSize")]
    pub cache_size: Option<u64>,
    /// Row cache size in MiB.
    ///
    /// Unset derives the row cache from the block cache (the historical
    /// behaviour), `0` disables the row cache, and any other value allocates
    /// exactly that many MiB for it.
    #[serde(alias = "RowCacheSize")]
    pub row_cache_size: Option<u32>,
    #[serde(alias = "Compression")]
    pub compression: Option<String>,
    #[serde(alias = "WriteBufferSize")]
    pub write_buffer_size: Option<u64>,
    #[serde(alias = "MaxOpenFiles")]
    pub max_open_files: Option<u32>,
    #[serde(alias = "ReadOnly")]
    pub read_only: Option<bool>,
    /// Maximum MDBX virtual map ceiling in GiB (defaults to 256 GiB on 64-bit).
    #[serde(alias = "MdbxMaxMapSizeGib")]
    pub mdbx_max_map_size_gib: Option<u64>,
    /// MDBX datafile growth step in MiB (defaults to 128 MiB).
    #[serde(alias = "MdbxGrowthStepMib")]
    pub mdbx_growth_step_mib: Option<u64>,
    /// Maximum concurrent MDBX MVCC read transactions (defaults to 1024).
    #[serde(alias = "MdbxMaxReaders")]
    pub mdbx_max_readers: Option<u32>,
    /// Deprecated `[storage.prefetch]` table; accepted and ignored (the layered
    /// `ReadCache` has been removed in favor of MDBX `mmap` + `HotKeyCache`).
    #[serde(alias = "Prefetch")]
    pub prefetch: PrefetchSection,
}

/// Deprecated `[storage.prefetch]` configuration retained only so existing
/// operator TOML files continue to parse. Setting `enabled = true` logs a
/// warning at startup and has no effect.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct PrefetchSection {
    #[serde(alias = "Enabled")]
    pub enabled: Option<bool>,
    #[serde(alias = "Count")]
    pub count: Option<usize>,
    #[serde(alias = "ConfidenceThreshold")]
    pub confidence_threshold: Option<u8>,
    #[serde(alias = "MinObservations")]
    pub min_observations: Option<u32>,
    #[serde(alias = "Limits")]
    pub limits: PrefetchLimitsSection,
}

/// Deprecated `[storage.prefetch.limits]` table.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct PrefetchLimitsSection {
    #[serde(alias = "MaxScanKeys")]
    pub max_scan_keys: Option<usize>,
    #[serde(alias = "MaxAdmitKeys")]
    pub max_admit_keys: Option<usize>,
    #[serde(alias = "MaxAdmitBytes")]
    pub max_admit_bytes: Option<usize>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct BlockchainSection {
    /// Block time in milliseconds (ms)
    pub block_time: Option<u64>,
    /// Maximum transactions per block
    pub max_transactions_per_block: Option<u32>,
    /// Maximum free transactions per block
    pub max_free_transactions_per_block: Option<u32>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ExecutionSection {
    /// `canonical`, `auto`, or `verify`; invalid values are rejected at startup.
    #[serde(alias = "Mode")]
    pub mode: String,
    /// Enables observation-only persistence profiling.
    ///
    /// Profiling feeds the MPT stage and native hook telemetry families through
    /// `neo_mpt_stage_seconds_total` and `neo_native_hook_seconds_total`. It
    /// reads clocks around work the pipeline performs anyway and never changes
    /// execution results.
    #[serde(alias = "Profiling")]
    pub profiling: bool,
    /// Enables speculative parallel transaction execution (Block-STM).
    ///
    /// The scheduler executes a block's transactions on the Rayon pool against
    /// isolated overlays and then commits them in block order, re-executing any
    /// transaction whose read set a predecessor invalidated. Results, receipts,
    /// notifications and faults are identical to the serial loop by
    /// construction; only the wall-clock work moves. Disabled by default so
    /// NeoSystem embedders, neo-node defaults, and `config.example.toml` agree
    /// (MainNet-sparse blocks often do not benefit from STM).
    #[serde(alias = "ParallelEnabled")]
    pub parallel_enabled: bool,
}

impl Default for ExecutionSection {
    fn default() -> Self {
        Self {
            mode: "auto".to_string(),
            profiling: false,
            parallel_enabled: false,
        }
    }
}

#[derive(Clone, Deserialize, Default, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct RpcSection {
    #[serde(alias = "Enabled")]
    pub enabled: bool,
    #[serde(alias = "BindAddress")]
    pub bind_address: Option<String>,
    #[serde(alias = "Port")]
    pub port: Option<u16>,
    #[serde(alias = "EnableCors")]
    pub cors_enabled: Option<bool>,
    #[serde(alias = "AllowOrigins")]
    pub allow_origins: Vec<String>,
    /// Optional IP/CIDR allowlist enforced fail-closed at the RPC HTTP gate
    /// (e.g. `["127.0.0.1", "::1", "10.20.0.0/16"]`). Empty allows all peers.
    #[serde(alias = "AllowedIps")]
    pub allowed_ips: Vec<String>,
    #[serde(alias = "MaxConcurrentConnections", alias = "MaxConnections")]
    pub max_connections: Option<usize>,
    #[serde(alias = "MaxRequestBodySize")]
    pub max_request_body_size: Option<usize>,
    /// Maximum requests per second per client IP; `0` disables the limiter.
    /// Unset keeps the RPC server default.
    #[serde(alias = "MaxRequestsPerSecond")]
    pub max_requests_per_second: Option<u32>,
    /// Burst capacity of the per-method limiter; `0` uses
    /// `max_requests_per_second`. Unset keeps the RPC server default.
    #[serde(alias = "RateLimitBurst")]
    pub rate_limit_burst: Option<u32>,
    /// HTTP requests admitted per peer IP per second before the body is read.
    /// Unset derives it from `max_requests_per_second`; `0` disables it.
    #[serde(alias = "AdmissionRequestsPerSecond")]
    pub admission_requests_per_second: Option<u32>,
    /// Burst capacity of the admission limiter; unset or `0` derives it.
    #[serde(alias = "AdmissionBurst")]
    pub admission_burst: Option<u32>,
    #[serde(alias = "MaxGasInvoke")]
    pub max_gas_invoke: Option<f64>,
    #[serde(alias = "MaxFee")]
    pub max_fee: Option<f64>,
    #[serde(alias = "MaxIteratorResultItems", alias = "max_iterator_results")]
    pub max_iterator_result_items: Option<usize>,
    #[serde(alias = "MaxItemResponseSize")]
    pub max_item_response_size: Option<usize>,
    #[serde(alias = "MaxResultStackSize")]
    pub max_result_stack_size: Option<usize>,
    #[serde(alias = "MaxNotificationsSize")]
    pub max_notifications_size: Option<usize>,
    #[serde(alias = "MaxStackSize")]
    pub max_stack_size: Option<usize>,
    #[serde(alias = "KeepAliveTimeout")]
    pub keep_alive_timeout: Option<i32>,
    #[serde(alias = "RequestHeadersTimeout")]
    pub request_headers_timeout: Option<u64>,
    #[serde(alias = "AuthEnabled")]
    pub auth_enabled: bool,
    #[serde(alias = "SessionEnabled")]
    pub session_enabled: Option<bool>,
    #[serde(alias = "MaxSessions")]
    pub max_sessions: Option<i32>,
    #[serde(alias = "SessionExpirationTime")]
    pub session_expiration_time: Option<u64>,
    #[serde(alias = "FindStoragePageSize")]
    pub find_storage_page_size: Option<usize>,
    #[serde(alias = "UnhandledExceptionPolicy")]
    pub unhandled_exception_policy: Option<String>,
    #[serde(alias = "RpcUser")]
    pub rpc_user: Option<Zeroizing<String>>,
    #[serde(alias = "RpcPass")]
    pub rpc_pass: Option<Zeroizing<String>>,
    #[serde(alias = "SslCert")]
    pub tls_cert_file: Option<String>,
    #[serde(alias = "SslCertPassword")]
    pub tls_cert_password: Option<Zeroizing<String>>,
    #[serde(alias = "TrustedAuthorities")]
    pub trusted_authorities: Vec<String>,
    #[serde(alias = "DisabledMethods")]
    pub disabled_methods: Vec<String>,
    /// Whether `invokefunction`/`invokescript` (`useDiagnostic = true`) and diagnostic trace RPCs are allowed (off by default).
    #[serde(alias = "AllowDiagnostic")]
    pub allow_diagnostic: Option<bool>,
    /// Explicitly opt in to non-standard `experimental_*` RPC methods (off by default).
    #[serde(alias = "EnableExperimentalMethods")]
    pub enable_experimental_methods: Option<bool>,
    /// Explicitly opt in to the `POST /mcp` HTTP route when built with `mcp` (off by default).
    #[serde(alias = "EnableMcp")]
    pub enable_mcp: Option<bool>,
    /// Explicitly opt in to `DeferredRelayService` and `*deferredtransaction*` RPCs (off by default).
    #[serde(alias = "EnableDeferredRelay")]
    pub enable_deferred_relay: Option<bool>,
    /// Jail root for `openwallet` paths. Unset defaults to `{storage.path}/wallets`
    /// (created at config build time). An empty string refuses openwallet outside tests.
    #[serde(alias = "WalletDirectory")]
    pub wallet_directory: Option<String>,
    /// Maximum JSON-RPC batch size. Unset keeps the RPC server default (10).
    #[serde(alias = "MaxBatchSize")]
    pub max_batch_size: Option<usize>,
}

impl fmt::Debug for RpcSection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RpcSection")
            .field("enabled", &self.enabled)
            .field("bind_address", &self.bind_address)
            .field("port", &self.port)
            .field("cors_enabled", &self.cors_enabled)
            .field("allow_origins", &self.allow_origins)
            .field("max_connections", &self.max_connections)
            .field("auth_enabled", &self.auth_enabled)
            .field("rpc_user", &self.rpc_user.as_ref().map(|_| "[REDACTED]"))
            .field("rpc_pass", &self.rpc_pass.as_ref().map(|_| "[REDACTED]"))
            .field("tls_cert_file", &self.tls_cert_file)
            .field(
                "tls_cert_password",
                &self.tls_cert_password.as_ref().map(|_| "[REDACTED]"),
            )
            .field("disabled_methods", &self.disabled_methods)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ApplicationLogsSection {
    #[serde(alias = "Enabled")]
    pub enabled: bool,
    #[serde(alias = "Path")]
    pub path: Option<String>,
    #[serde(alias = "Network")]
    pub network: Option<u32>,
    #[serde(alias = "MaxStackSize")]
    pub max_stack_size: Option<usize>,
    #[serde(alias = "Debug")]
    pub debug: Option<bool>,
    #[serde(alias = "UnhandledExceptionPolicy")]
    pub unhandled_exception_policy: Option<String>,
    /// Optional sliding window of recent blocks to retain on disk (`None` keeps all history).
    #[serde(alias = "RetentionBlocks")]
    pub retention_blocks: Option<u32>,
}

/// Configuration for block state-reads capture (`getblockstatereads`).
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct StateReadsSection {
    #[serde(alias = "Enabled")]
    pub enabled: bool,
    /// Feature-store path for durable read-sets across restarts.
    /// Defaults to `StateReads_{0}` under the plugins data directory.
    /// Set `persist = false` to run with the bounded in-memory cache only.
    #[serde(alias = "Path")]
    pub path: Option<String>,
    #[serde(alias = "Persist")]
    pub persist: Option<bool>,
    #[serde(alias = "Network")]
    pub network: Option<u32>,
    #[serde(alias = "MaxCachedBlocks")]
    pub max_cached_blocks: Option<usize>,
    #[serde(alias = "MaxCachedBytes")]
    pub max_cached_bytes: Option<usize>,
    /// Optional sliding window of recent blocks to retain on disk (`None` keeps all history).
    #[serde(alias = "RetentionBlocks")]
    pub retention_blocks: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct StateServiceSection {
    #[serde(alias = "Enabled")]
    pub enabled: bool,
    #[serde(alias = "Path")]
    pub path: Option<String>,
    #[serde(alias = "FullState")]
    pub full_state: Option<bool>,
    #[serde(alias = "Network")]
    pub network: Option<u32>,
    #[serde(alias = "AutoVerify")]
    pub auto_verify: Option<bool>,
    #[serde(alias = "MaxFindResultItems")]
    pub max_find_result_items: Option<usize>,
    #[serde(alias = "UnhandledExceptionPolicy")]
    pub unhandled_exception_policy: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct TokensTrackerSection {
    #[serde(alias = "Enabled")]
    pub enabled: bool,
    #[serde(alias = "DBPath")]
    pub db_path: Option<String>,
    #[serde(alias = "TrackHistory")]
    pub track_history: Option<bool>,
    #[serde(alias = "MaxResults")]
    pub max_results: Option<u32>,
    #[serde(alias = "Network")]
    pub network: Option<u32>,
    #[serde(alias = "EnabledTrackers")]
    pub enabled_trackers: Vec<String>,
    #[serde(alias = "UnhandledExceptionPolicy")]
    pub unhandled_exception_policy: Option<String>,
    /// Optional sliding window of recent blocks for transfer history (`None` keeps all history).
    #[serde(alias = "RetentionBlocks")]
    pub retention_blocks: Option<u32>,
    /// Optional per-account cap on retained recent transfers per direction (`None` keeps all).
    #[serde(alias = "MaxTransfersPerAccount")]
    pub max_transfers_per_account: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct OracleServiceSection {
    #[serde(alias = "Enabled")]
    pub enabled: bool,
    #[serde(alias = "Network")]
    pub network: Option<u32>,
    #[serde(alias = "Nodes")]
    pub nodes: Vec<String>,
    #[serde(alias = "MaxTaskTimeout")]
    pub max_task_timeout: Option<u64>,
    #[serde(alias = "MaxOracleTimeout")]
    pub max_oracle_timeout: Option<u64>,
    #[serde(alias = "AllowPrivateHost")]
    pub allow_private_host: Option<bool>,
    #[serde(alias = "AllowedContentTypes")]
    pub allowed_content_types: Vec<String>,
    #[serde(alias = "Https")]
    pub https: Option<OracleServiceHttpsSection>,
    #[serde(alias = "NeoFS")]
    pub neofs: Option<OracleServiceNeoFsSection>,
    #[serde(alias = "AutoStart")]
    pub auto_start: Option<bool>,
    #[serde(alias = "UnhandledExceptionPolicy")]
    pub unhandled_exception_policy: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct OracleServiceHttpsSection {
    #[serde(alias = "Timeout")]
    pub timeout: Option<u64>,
    #[serde(alias = "MaxRedirects")]
    pub max_redirects: Option<i64>,
}

#[derive(Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct OracleServiceNeoFsSection {
    #[serde(alias = "EndPoint")]
    pub endpoint: Option<String>,
    #[serde(alias = "Timeout")]
    pub timeout: Option<u64>,
    #[serde(alias = "BearerToken")]
    pub bearer_token: Option<Zeroizing<String>>,
    #[serde(alias = "BearerSignature")]
    pub bearer_signature: Option<Zeroizing<String>>,
    #[serde(alias = "BearerSignatureKey")]
    pub bearer_signature_key: Option<Zeroizing<String>>,
    #[serde(alias = "WalletConnect")]
    pub wallet_connect: Option<bool>,
    #[serde(alias = "AutoSignBearer")]
    pub auto_sign_bearer: Option<bool>,
    #[serde(alias = "UseGrpc")]
    pub use_grpc: Option<bool>,
}

impl fmt::Debug for OracleServiceNeoFsSection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OracleServiceNeoFsSection")
            .field("endpoint", &self.endpoint)
            .field("timeout", &self.timeout)
            .field(
                "bearer_token",
                &self.bearer_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "bearer_signature",
                &self.bearer_signature.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "bearer_signature_key",
                &self.bearer_signature_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field("wallet_connect", &self.wallet_connect)
            .field("auto_sign_bearer", &self.auto_sign_bearer)
            .field("use_grpc", &self.use_grpc)
            .finish()
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct DbftSection {
    #[serde(alias = "Enabled")]
    pub enabled: bool,
    #[serde(alias = "RecoveryLogs")]
    pub recovery_logs: Option<String>,
    #[serde(alias = "IgnoreRecoveryLogs")]
    pub ignore_recovery_logs: Option<bool>,
    #[serde(alias = "AutoStart")]
    pub auto_start: Option<bool>,
    /// Minimum connected peers for the first synchronized round of a signing role.
    pub min_sync_peers: Option<u16>,
    /// Enable bounded local recovery for role-managed dBFT. Monitoring stays on.
    pub auto_recover: Option<bool>,
    #[serde(alias = "Network")]
    pub network: Option<u32>,
    #[serde(alias = "MaxBlockSize")]
    pub max_block_size: Option<u32>,
    #[serde(alias = "MaxBlockSystemFee")]
    pub max_block_system_fee: Option<i64>,
    #[serde(alias = "UnhandledExceptionPolicy")]
    pub unhandled_exception_policy: Option<String>,
    #[serde(alias = "RemoteSigner")]
    pub remote_signer: Option<DbftRemoteSignerSection>,
}

/// `[dbft.remote_signer]` SecureSign workload-HMAC gRPC signer settings.
/// Plaintext tokens are intentionally not accepted here (`deny_unknown_fields`);
/// provide the hex-encoded token via `workload_token_file` or
/// `SECURE_SIGN_WORKLOAD_TOKEN` environment variable.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct DbftRemoteSignerSection {
    #[serde(alias = "Enabled")]
    pub enabled: bool,
    /// SecureSign endpoint (`host:port` or `http://host:port`), typically over WireGuard.
    #[serde(alias = "Endpoint")]
    pub endpoint: String,
    /// Validator SEC1 public key hex (33-byte compressed recommended, optional `0x` prefix).
    #[serde(alias = "PublicKey")]
    pub public_key: String,
    /// Per-RPC timeout in milliseconds (default 1500 ms).
    #[serde(alias = "TimeoutMs")]
    pub timeout_ms: Option<u64>,
    #[serde(alias = "WorkloadId")]
    pub workload_id: Option<String>,
    #[serde(alias = "WorkloadRole")]
    pub workload_role: Option<String>,
    #[serde(alias = "WorkloadTokenFile")]
    pub workload_token_file: Option<String>,
}

/// Runtime-only election policy. Legacy plugin users retain their existing start behavior.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DbftRole {
    pub account: Option<neo_primitives::UInt160>,
    pub standby: bool,
    pub min_sync_peers: usize,
    pub auto_recover: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct DbftSettings {
    pub role: Option<DbftRole>,
    pub recovery_logs: String,
    pub ignore_recovery_logs: bool,
    pub auto_start: bool,
    pub network: u32,
    pub max_block_size: u32,
    pub max_block_system_fee: i64,
    pub exception_policy: UnhandledExceptionPolicy,
    pub remote_signer: Option<DbftRemoteSignerSection>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct LoggingSection {
    #[serde(alias = "Active")]
    pub active: bool,
    pub level: Option<String>,
    pub format: Option<String>,
    #[serde(alias = "ConsoleOutput")]
    pub console_output: bool,
    #[serde(alias = "FileEnabled")]
    pub file_enabled: bool,
    #[serde(alias = "Path", alias = "path")]
    pub file_path: Option<String>,
    pub max_file_size: Option<String>,
    pub max_files: Option<u32>,
}

impl Default for LoggingSection {
    fn default() -> Self {
        Self {
            active: true,
            level: Some("info".to_string()),
            format: None,
            console_output: true,
            file_enabled: false,
            file_path: Some("Logs".to_string()),
            max_file_size: None,
            max_files: None,
        }
    }
}

#[derive(Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct UnlockWalletSection {
    #[serde(alias = "Path")]
    pub path: Option<String>,
    #[serde(alias = "Password")]
    pub password: Option<Zeroizing<String>>,
    #[serde(alias = "IsActive")]
    pub is_active: bool,
}

impl fmt::Debug for UnlockWalletSection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UnlockWalletSection")
            .field("path", &self.path)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .field("is_active", &self.is_active)
            .finish()
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ContractsSection {
    #[serde(alias = "NeoNameService")]
    pub neo_name_service: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct PluginsSection {
    #[serde(alias = "DownloadUrl")]
    pub download_url: String,
    #[serde(alias = "Prerelease")]
    pub prerelease: bool,
    #[serde(alias = "Version")]
    pub version: Option<String>,
}

impl Default for PluginsSection {
    fn default() -> Self {
        Self {
            download_url: "https://api.github.com/repos/neo-project/neo/releases".to_string(),
            prerelease: false,
            version: None,
        }
    }
}

/// Consensus configuration section
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ConsensusSection {
    /// Whether consensus is enabled
    pub enabled: bool,
    /// Whether to auto-start consensus
    pub auto_start: Option<bool>,
}

/// Telemetry configuration section
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct TelemetrySection {
    /// Metrics configuration
    pub metrics: Option<TelemetryMetricsSection>,
}

/// Telemetry metrics configuration
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct TelemetryMetricsSection {
    /// Whether metrics are enabled
    pub enabled: bool,
    /// Metrics port
    pub port: Option<u16>,
    /// Metrics bind address
    pub bind_address: Option<String>,
}

/// Mempool configuration section
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct MempoolSection {
    /// Maximum transactions in mempool
    pub max_transactions: Option<usize>,
    /// Maximum transactions per sender
    pub max_transactions_per_sender: Option<usize>,
    /// File the pooled transactions are written to on a clean shutdown and
    /// read back into the unverified set at the next start. Unset: not kept.
    pub persistence_path: Option<String>,
    /// Optional interval (seconds) for periodically rebroadcasting locally
    /// submitted (`sendrawtransaction`) pending transactions still in the
    /// verified mempool. `None` or `0` disables automatic rebroadcasting.
    #[serde(alias = "RebroadcastIntervalSecs")]
    pub rebroadcast_interval_secs: Option<u64>,
}

/// Shared by TOML and clap. Pins name the exact signed bytes, not a logical ID.
pub(crate) fn parse_ncsp_package_sha256(raw: &str) -> Result<[u8; 32], &'static str> {
    const INVALID: &str = "NCSP package SHA-256 must be exactly 64 hexadecimal characters";
    if raw.len() != 64 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(INVALID);
    }
    neo_cryptography::Hex::decode(raw)
        .map_err(|_| INVALID)?
        .try_into()
        .map_err(|_| INVALID)
}

fn deserialize_package_sha256<'de, D: serde::Deserializer<'de>>(
    value: D,
) -> Result<Option<[u8; 32]>, D::Error> {
    parse_ncsp_package_sha256(&String::deserialize(value)?)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

/// Inclusive first heights the receiver needs through an indexed checkpoint.
/// These describe installation coverage, independent of live pruning.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct RequiredHistory {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ledger_from: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transactions_from: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub application_logs_from: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_reads_from: Option<u32>,
}

impl RequiredHistory {
    pub(crate) fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            *self != Self::default(),
            "fast_sync.require_history must specify at least one starting height"
        );
        for (name, value) in [
            ("ledger_from", self.ledger_from),
            ("transactions_from", self.transactions_from),
            ("application_logs_from", self.application_logs_from),
        ] {
            anyhow::ensure!(
                value != Some(0),
                "fast_sync.require_history.{name} starts at block 1 or later"
            );
        }
        Ok(())
    }
}

/// One-shot chain bootstrap from an NGD data package or custom package URL.
///
/// When enabled, the node downloads either:
/// - a user-specified direct package URL (`.acc.zip` / `.acc` / `.ncsp`) via `url`,
/// - a custom NGD-compatible catalog JSON when `url` ends with `.json`, or
/// - by default (when `url` and `source_url` are unset), the signed MainNet
///   NCSP catalog, or the NGD catalog on TestNet.
///
/// Downloads use concurrent HTTP `Range` segments with crash-safe resumption.
/// Indexed NCSP packages additionally require explicit trust in the signing key.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct FastSyncSection {
    /// Enables the package bootstrap even when the storage directory already
    /// contains a chain. Off by default.
    pub enabled: bool,
    /// When true (the default), a missing or empty storage directory starts
    /// fast sync on MainNet and TestNet without `--fast-sync`.
    pub auto: bool,
    /// Optional user-specified package URL (`.acc.zip` / `.acc` / `.ncsp`) or
    /// catalog URL (`.json`). An NGD URL selects the NGD package path.
    #[serde(alias = "package_url")]
    pub url: Option<String>,
    /// Optional expected 32-character hex MD5 digest when `url` points directly
    /// to a package archive.
    pub md5: Option<String>,
    /// Concurrent HTTP `Range` connections for fast download (clamped to `1..=64`).
    pub connections: usize,
    /// Catalog URL used when `url` is unset. Leave unset to select the signed
    /// MainNet NCSP catalog or the TestNet NGD catalog. Set this to
    /// `https://sync.ngd.network/config.json` to use NGD packages on MainNet.
    pub source_url: Option<String>,
    /// Directory the package archive lands in.
    pub cache_dir: String,
    /// Keep the package archive after a successful import instead of
    /// deleting it. The full mainnet package is several GiB.
    pub keep_package: bool,
    /// Require operator-signed NCSP v4 indexes for local imports and fast sync.
    /// The operator's public key must be supplied via NEO_NCSP_ML_DSA_PUBKEY.
    pub trust_indexes: bool,
    /// Exact operator-signed v4 file reported by ncsp inspect. Also checked
    /// against the installed source on subsequent starts without a download.
    #[serde(default, deserialize_with = "deserialize_package_sha256")]
    pub package_sha256: Option<[u8; 32]>,
    /// Pinned NCSP state root (`HEIGHT:ROOT`).
    pub trusted_state_root: Option<String>,
    /// Trusted local v4 policy file, relative to the node's working directory.
    pub ncsp_policy: Option<PathBuf>,
    /// Optional minimum continuous history for this receiver at installation.
    pub require_history: Option<RequiredHistory>,
}

pub(crate) const DEFAULT_FAST_SYNC_CONNECTIONS: usize = 16;

impl Default for FastSyncSection {
    fn default() -> Self {
        Self {
            enabled: false,
            auto: true,
            url: None,
            md5: None,
            connections: DEFAULT_FAST_SYNC_CONNECTIONS,
            source_url: None,
            cache_dir: "./data/bootstrap".to_string(),
            keep_package: false,
            trust_indexes: false,
            package_sha256: None,
            trusted_state_root: None,
            ncsp_policy: None,
            require_history: None,
        }
    }
}

impl FastSyncSection {
    pub(crate) fn validate_package_pin(&self) -> anyhow::Result<()> {
        if let Some(required) = &self.require_history {
            required.validate()?;
            anyhow::ensure!(
                self.trust_indexes && self.package_sha256.is_some(),
                "fast_sync.require_history requires explicit index trust and a pinned v4 package SHA-256"
            );
        }
        if let Some(policy) = &self.ncsp_policy {
            if policy.to_str().is_some_and(|name| name.trim().is_empty()) {
                anyhow::bail!(
                    "--ncsp-policy / fast_sync.ncsp_policy requires a nonempty file path"
                );
            }
            if !self.trust_indexes
                || self.package_sha256.is_none()
                || self
                    .trusted_state_root
                    .as_deref()
                    .is_none_or(|pin| pin.trim().is_empty())
            {
                anyhow::bail!(
                    "NCSP policy requires --trust-ncsp-indexes, --ncsp-package-sha256 and --trusted-state-root or their [fast_sync] equivalents"
                );
            }
        }
        if self.package_sha256.is_some() && !self.trust_indexes {
            anyhow::bail!(
                "--ncsp-package-sha256 / fast_sync.package_sha256 requires explicit --trust-ncsp-indexes or fast_sync.trust_indexes = true"
            );
        }
        Ok(())
    }
}

/// One-shot chain bootstrap from a NeoFS archive container.
///
/// When enabled, the node streams the container's block objects into the
/// regular import path before joining the network: one serialized block per
/// object, indexed by a numeric attribute and guarded by a container-level
/// `Magic` attribute (the neo-go blockfetcher container layout). The
/// network code requires the `neofs-sync` build feature.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct NeoFsSyncSection {
    /// Enables the automatic archive bootstrap. Off by default.
    pub enabled: bool,
    /// NeoFS storage node gRPC endpoints, e.g.
    /// `grpc://node1.frostfs.info:8080`.
    pub addresses: Vec<String>,
    /// Base58 container ID holding the block archive objects.
    pub container_id: String,
    /// Numeric attribute naming each block's height. The container itself
    /// must carry the `Magic` attribute with the decimal network magic.
    pub block_attribute: String,
    /// Concurrent object downloads. Applied blocks stay strictly ordered.
    pub workers: usize,
    /// Objects per SearchV2 page (clamped to the NeoFS maximum of 1000).
    pub search_page_size: u32,
    /// Highest block to fetch; 0 fetches the archive tip.
    pub stop_at: u32,
}

impl Default for NeoFsSyncSection {
    fn default() -> Self {
        Self {
            enabled: false,
            addresses: Vec::new(),
            container_id: String::new(),
            // neo-go `DefaultBlockAttribute`.
            block_attribute: "Block".to_string(),
            workers: 8,
            search_page_size: 1000,
            stop_at: 0,
        }
    }
}

#[cfg(test)]
mod privacy_section_tests {
    use super::*;

    #[test]
    fn privacy_section_defaults_to_ml_kem_768() {
        let section = PrivacySection::default();
        assert!(!section.enabled);
        assert_eq!(section.encryption_mode, "ml_kem_768");
        assert!(section.committee_epoch_id.is_none());
        let rendered = format!("{section:?}");
        assert!(rendered.contains("ml_kem_768"), "unexpected: {rendered}");
    }
}

#[cfg(test)]
mod remote_signer_section_tests {
    use super::*;

    #[test]
    fn rejects_plaintext_workload_token_field() {
        let toml_text = r#"
endpoint = "127.0.0.1:51001"
public_key = "02000000000000000000000000000000000000000000000000000000000000000001"
workload_token = "deadbeef"
"#;
        assert!(toml::from_str::<DbftRemoteSignerSection>(toml_text).is_err());
    }

    #[test]
    fn accepts_snake_and_pascal_case_fields() {
        let section: DbftRemoteSignerSection = toml::from_str(
            r#"
Enabled = true
Endpoint = "127.0.0.1:51001"
PublicKey = "02aa"
TimeoutMs = 800
WorkloadTokenFile = "/run/secrets/securesign.token"
"#,
        )
        .expect("valid RemoteSigner section");
        assert!(section.enabled);
        assert_eq!(section.endpoint, "127.0.0.1:51001");
        assert_eq!(section.timeout_ms, Some(800));
        assert_eq!(
            section.workload_token_file.as_deref(),
            Some("/run/secrets/securesign.token")
        );
    }
}
